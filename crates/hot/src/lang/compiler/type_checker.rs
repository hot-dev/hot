// Type checker for Hot.
//
// Hot is gradually typed - it supports both dynamic typing (like JavaScript)
// and static typing (like TypeScript). The type checker validates type annotations
// when present and infers types where possible.

use crate::lang::ast::{
    Flow, FlowType, FnCall, FnDef, MatchArm, Namespace, Program, Ref, Source, Value, Var,
};
use crate::lang::compiler::core_registry::CoreVariableRegistry;
use crate::lang::compiler::local_names;
use crate::lang::errors::{
    CompilerError, CompilerErrors, CompilerResult, ErrorLocation, MatchSubject,
};
use crate::val::Val;
use ahash::{AHashMap, AHashSet};
use std::path::PathBuf;
use std::sync::Arc;

/// Walk a value tree and collect every `FnDef` reachable from it.
///
/// Multi-arity functions can show up either as a single `Value::Fn(Vec<FnDef>)`
/// (comma-joined arities) or as a `Value::MultipleValues([Value::Fn(...),
/// Value::Fn(...), ...])` when the same name is declared with multiple
/// top-level statements. This helper flattens both shapes into one list so
/// arity-based checks see every defined arity.
fn collect_fn_defs<'a>(value: &'a Value, out: &mut Vec<&'a FnDef>) {
    match value {
        Value::Fn(defs) => {
            for d in defs {
                out.push(d);
            }
        }
        Value::MultipleValues(values) => {
            for v in values {
                collect_fn_defs(v, out);
            }
        }
        _ => {}
    }
}

/// A type alias as declared, until every name it could mention is known.
struct AliasBase {
    namespace: String,
    base: crate::lang::ast::TypeExpr,
    /// Declared with `where`: its values are plain ones of the base.
    refined: bool,
}

/// Recursively traverse a `Value`, invoking `visit` on every nested `Value`
/// (including the value itself). Used by `collect_known_types` to find
/// `TypeDef`s declared inside function bodies, lambda bodies, flow arms, etc.
pub(crate) fn walk_values<'a>(value: &'a Value, visit: &mut impl FnMut(&'a Value)) {
    visit(value);
    match value {
        Value::Fn(defs) => {
            for d in defs {
                walk_values(&d.body, visit);
            }
        }
        Value::Lambda(lambda) => walk_values(&lambda.body, visit),
        Value::Flow(flow) => {
            for expr in &flow.expressions {
                walk_values(expr, visit);
            }
        }
        Value::FnCall(call) => {
            walk_values(&call.function, visit);
            for arg in &call.args {
                walk_values(&arg.value, visit);
            }
        }
        Value::MultipleValues(values) => {
            for v in values {
                walk_values(v, visit);
            }
        }
        Value::Cond(_, pred, flow) => {
            walk_values(pred, visit);
            for expr in &flow.expressions {
                walk_values(expr, visit);
            }
        }
        Value::CondDefault(flow) => {
            for expr in &flow.expressions {
                walk_values(expr, visit);
            }
        }
        Value::Match(m) => {
            walk_values(&m.value, visit);
            for arm in &m.arms {
                walk_values(&arm.body, visit);
            }
        }
        Value::MatchArm(arm) => walk_values(&arm.body, visit),
        Value::Raw(inner) | Value::Do(inner) | Value::Spread(inner) => walk_values(inner, visit),
        Value::TypeImplementation(ti) => walk_values(&ti.implementation, visit),
        Value::TemplateLiteral(tmpl) => {
            for part in &tmpl.parts {
                if let crate::lang::ast::TemplatePart::Expression(e) = part {
                    walk_values(e, visit);
                }
            }
        }
        _ => {}
    }
}

/// A `match` subject typed as a literal union, for exhaustiveness checks.
struct LiteralUnionSubject {
    /// Name used in diagnostics: `Severity`, `Severity?`, or `"a" | "b"`.
    name: String,
    /// Members in declaration order, plus `null` for a nullable subject.
    members: Vec<LiteralType>,
    is_open: bool,
}

/// Literal types for enum-style unions (e.g., "apple" | "banana" | "orange")
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LiteralType {
    Str(String),
    Int(i64),
    Dec(String), // Store as string to preserve precision
    Bool(bool),
    Null,
}

impl std::fmt::Display for LiteralType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LiteralType::Str(s) => write!(f, "\"{}\"", s),
            LiteralType::Int(n) => write!(f, "{}", n),
            LiteralType::Dec(d) => write!(f, "{}", d),
            LiteralType::Bool(b) => write!(f, "{}", b),
            LiteralType::Null => write!(f, "null"),
        }
    }
}

/// Type expressions for Hot's type system. A node's parts are shared, so a
/// copy of a type costs its top node: an alias naming another one twice
/// (`Vec<A> | Map<Str, A>`) would otherwise double at every level.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TypeExpr {
    // Built-in types that match Val enum
    Int,
    Dec,
    Str,
    Bool,
    Vec(Arc<TypeExpr>),
    Map(Arc<TypeExpr>, Arc<TypeExpr>),
    Bytes,
    Byte,
    Null,

    // Literal types for enum-style unions
    Literal(LiteralType), // "apple", 42, true, null

    // Special types
    Any,                                      // Dynamic type
    Never,                                    // Bottom type
    Optional(Arc<TypeExpr>),                  // T?
    Union(Arc<[TypeExpr]>),                   // T | U
    Function(Arc<[TypeExpr]>, Arc<TypeExpr>), // (T, U) -> V
    Record {
        fields: Arc<AHashMap<String, TypeExpr>>,
        open: bool,
        type_name: Option<String>,
        /// Built by `type_name`'s constructor, so the value carries that
        /// type's tag: it is that type and no other, as the VM tests it.
        /// A map that only an annotation names stays structural.
        nominal: bool,
    }, // statically known map/record shape

    // User-defined types
    Named(String),                    // Custom type name
    Generic(String, Arc<[TypeExpr]>), // Generic<T, U>

    // Hot-specific type features
    Lazy(Arc<TypeExpr>),     // lazy T
    Variadic(Arc<TypeExpr>), // ...T
    Namespace(String),       // ::hot::math
    TypeRef(String),         // &Type references

    /// A type declared over a built-in one (`Money type Dec`), by its
    /// qualified name, with what it is declared over. Only a type an arrow
    /// runs from or to, or with constructors of its own, is kept by name:
    /// those take or make values the base doesn't. Any other resolves to
    /// its base, and most checks of this one read the base too (see
    /// [`TypeExpr::base`]).
    Newtype(Arc<str>, Arc<TypeExpr>),
}

impl TypeExpr {
    /// A union of `members` as they are.
    fn union_from(members: Vec<TypeExpr>) -> TypeExpr {
        TypeExpr::Union(members.into())
    }

    /// The type itself, or what a newtype is declared over.
    fn base(&self) -> &TypeExpr {
        match self {
            TypeExpr::Newtype(_, base) => base.base(),
            other => other,
        }
    }
}

/// Function signature with enhanced type information
#[derive(Debug, Clone)]
pub struct FunctionSignature {
    return_type: TypeExpr,
    parameter_types: Vec<TypeExpr>,
    variadic: bool,
    /// A project function's declared return type, when it is a declared
    /// type whose values carry its tag (see [`TypeChecker::is_nominal_type`]).
    /// `return_type` stays `Any` for project functions.
    nominal_return: Option<TypeExpr>,
    /// For each parameter declared by a refinement, a literal union or a
    /// newtype, how it is, and `None` for any other. Their
    /// `parameter_types` are what those are declared over, which dispatch
    /// tells apart from them.
    aliased: Vec<Option<ParamAlias>>,
}

/// A parameter whose annotation names an alias.
#[derive(Debug, Clone, PartialEq)]
pub struct ParamAlias {
    /// The annotation, as written.
    annotation: String,
    /// It names only literal unions, whose members its type spells out.
    literals_only: bool,
}

/// One arity of a top-level function: how many parameters it takes and
/// the return type it declares, as written.
#[derive(Debug, Clone)]
struct DeclaredArity {
    params: usize,
    variadic: bool,
    return_type: Option<String>,
}

/// What the qualified-variable pre-pass records about a top-level name a
/// call can name: a function's arities with the namespace that declares
/// them, or the function a var import (`local ::ns/fn`) names.
#[derive(Debug, Clone)]
enum DeclaredFunction {
    Arities {
        namespace: String,
        arities: Vec<DeclaredArity>,
    },
    Import(String),
}

/// Type implementation for type extensions
#[derive(Debug, Clone)]
pub struct Implementation {
    // Implementation details will be added when needed
}

/// Type definition for custom types.
///
/// Tracks the metadata the type checker needs to reason about
/// `enum`-shaped types: whether the enum is `open` (extensible by
/// `Source -> Enum.Variant` arrows from any package), and the set of
/// known variant short names. Open enums grow this set as new arrows
/// are registered; closed enums freeze it at declaration time.
#[derive(Debug, Clone, Default)]
pub struct TypeDefinition {
    /// True for an `open` declaration: `enum open { ... }` or an open
    /// literal union. Entries are keyed by short name, so this can merge
    /// types from different namespaces; enum checks use `enum_is_open`.
    pub is_open: bool,
    /// True for `enum open { ... }` declarations only. Open enums require
    /// a `_` default arm at every `match` site. An open literal union with
    /// the same short name in another namespace doesn't set it.
    pub enum_is_open: bool,
    /// Whether this `TypeDef` came from an `enum` declaration at all.
    /// Closed enums must be exhaustively matched (covered variants must
    /// equal the declared variant set); non-enum types skip that check.
    pub is_enum: bool,
    /// Whether this `TypeDef` is a struct/record declaration with inline
    /// fields (`Foo type { a: Int }`).
    pub is_struct: bool,
    /// Declared struct fields keyed by field name. Empty for non-struct types.
    pub fields: AHashMap<String, TypeExpr>,
    /// Short names of the variants known to belong to this enum. For
    /// closed enums, populated from `TypeDef.variants` at registration.
    /// For open enums, also extended each time a `Source -> Enum.X` arrow
    /// is registered with `X` as the variant short name.
    pub variants: AHashSet<String>,
    /// Payload type name for each variant (`variant_name -> type_ref`),
    /// when the variant declared an associated type like `Tri(Triangle)`.
    /// Unit variants (`Point`) and arrow-enrolled variants whose source
    /// type isn't recorded yet are absent from this map. Used by
    /// `coercion_available` to honor auto-unwrap on dispatch: a value
    /// of the variant's payload type can flow into a parameter typed
    /// as the enum without an explicit constructor call.
    pub variant_payloads: AHashMap<String, String>,
    /// Fully-qualified namespace where this type was declared
    /// (e.g. `::myapp/users`). Used to resolve bare type-name references
    /// inside `variant_payloads` to FQNs at lookup time so the
    /// implementation registry can use FQN keys without forcing the user
    /// to write fully-qualified payload types in their variant declarations.
    /// Empty for built-in primitives that don't have a real declaration site.
    pub declaring_namespace: String,
    /// True if this type was declared as a literal-union alias —
    /// `Foo type "a" | "b"` (closed) or `Foo type open "a" | "b"` (open).
    /// Distinguishes literal-union aliases from other shapes (struct,
    /// enum, plain alias to a primitive, …) when we need to reason about
    /// member accumulation or string→union coercion.
    pub is_literal_union: bool,
    /// Members of this literal union, accumulated across all declarations
    /// of the same type name in the same namespace. Empty for non-literal
    /// types. Order is insertion order (first declaration wins for
    /// duplicates); duplicates are silently deduped so re-extending with
    /// an existing member is a no-op rather than an error.
    pub literal_members: Vec<LiteralType>,
}

/// Enhanced type checking context
pub struct TypeContext {
    /// Stack of lexical scopes. The bottom (`scopes[0]`) holds globally-visible
    /// bindings (built-ins, current namespace top-level vars). Each function /
    /// lambda body push their own scope and pop it on exit. Variable lookup
    /// walks innermost-out.
    scopes: Vec<AHashMap<String, TypeExpr>>,
    /// Lazy parameter names per scope (parallel to `scopes`). A lazy
    /// parameter holds a thunk, which a call by its name skips, so it does
    /// not shadow a function of the same name.
    lazy_names: Vec<AHashSet<String>>,
    /// Parameter names per scope (parallel to `scopes`). Rebinding a name
    /// drops it: the binding's value isn't what the caller passed.
    param_names: Vec<AHashSet<String>>,
    /// Names a body binds to a type it declares, per scope (parallel to
    /// `scopes`). Such a name is the type, as a top-level type's is, so it
    /// doesn't shadow it.
    type_names: Vec<AHashSet<String>>,
    /// Shared, so a call's check takes a name's signatures without
    /// copying them.
    functions: AHashMap<String, Arc<Vec<FunctionSignature>>>,
    types: AHashMap<String, TypeDefinition>,
    implementations: AHashMap<String, Vec<Implementation>>, // Type -> [Implementation]
    current_namespace: String,
    /// Namespace aliases active in the current namespace, e.g. "::ctx" -> "::hot::ctx".
    /// Used to resolve qualified function calls written via the alias form.
    current_aliases: AHashMap<String, String>,
}

impl Default for TypeContext {
    fn default() -> Self {
        Self::new()
    }
}

impl TypeContext {
    pub fn new() -> Self {
        let mut context = Self {
            // Start with a single global scope. Per-namespace bindings live
            // here too — `enter_namespace` clears them on entry. Function /
            // lambda body scopes are pushed on top.
            scopes: vec![AHashMap::new()],
            lazy_names: vec![AHashSet::new()],
            param_names: vec![AHashSet::new()],
            type_names: vec![AHashSet::new()],
            functions: AHashMap::new(),
            types: AHashMap::new(),
            implementations: AHashMap::new(),
            current_namespace: "::".to_string(),
            current_aliases: AHashMap::new(),
        };

        // Add built-in functions with their type signatures
        context.add_builtin_functions();
        context.add_builtin_types();
        context
    }

    /// Push a new lexical scope (function/lambda body).
    pub fn push_scope(&mut self) {
        self.scopes.push(AHashMap::new());
        self.lazy_names.push(AHashSet::new());
        self.param_names.push(AHashSet::new());
        self.type_names.push(AHashSet::new());
    }

    /// Pop the topmost lexical scope. No-op if only the global scope is left.
    pub fn pop_scope(&mut self) {
        if self.scopes.len() > 1 {
            self.scopes.pop();
            self.lazy_names.pop();
            self.param_names.pop();
            self.type_names.pop();
        }
    }

    /// Pop the topmost lexical scope, keeping in the scope below it the
    /// names it bound. A top-level binding's value (`r serial { n 5 ... }`,
    /// `r { n 5 ... }`) binds into the namespace at run time, as a block in
    /// a function body binds into the body. So does a function it binds,
    /// of one signature or several: the compiler registers it under the
    /// namespace's path, where a call by its name finds it after the block,
    /// in another binding or a function body, ahead of a core function of
    /// that name.
    pub fn pop_scope_keeping_values(&mut self) {
        if self.scopes.len() > 1
            && let Some(scope) = self.scopes.pop()
        {
            self.lazy_names.pop();
            self.param_names.pop();
            let type_names = self.type_names.pop().unwrap_or_default();
            if let Some(parent) = self.type_names.last_mut() {
                parent.retain(|name| !scope.contains_key(name));
                parent.extend(type_names);
            }
            if let Some(parent) = self.scopes.last_mut() {
                parent.extend(scope);
            }
        }
    }

    /// Reset the global (bottom) scope and drop any pushed scopes — called
    /// when entering a new namespace so top-level bindings from the previous
    /// namespace don't leak in via short-name lookup.
    pub fn enter_namespace(&mut self, namespace: String) {
        self.scopes.clear();
        self.scopes.push(AHashMap::new());
        self.lazy_names.clear();
        self.lazy_names.push(AHashSet::new());
        self.param_names.clear();
        self.param_names.push(AHashSet::new());
        self.type_names.clear();
        self.type_names.push(AHashSet::new());
        self.current_namespace = namespace;
    }

    fn add_builtin_functions(&mut self) {
        // Arithmetic functions - register with both qualified and unqualified names
        // for core function auto-import compatibility.
        //
        // We register two forms so that pure-Int calls preserve the Int
        // return type (without it, `slice(items, sub(len, n))` falsely
        // rejects because `sub`'s return type would be `Int | Dec`):
        //   1. `(...Int) -> Int` — narrow form for Int-only calls
        //   2. `(...Int | Dec) -> Int | Dec` — full form for mixed calls
        // `find_matching_signature` walks signatures in order, so the
        // narrower one takes priority when applicable. A rest parameter is
        // what lets two forms stand for every count: each call clones these,
        // and few functions are called as often. `add` takes no arguments,
        // and `sub` takes at least one.
        let number = TypeExpr::union_from(vec![TypeExpr::Int, TypeExpr::Dec]);
        let math_sigs = |required: usize| {
            let form = |return_type: &TypeExpr, param: &TypeExpr| FunctionSignature {
                return_type: return_type.clone(),
                parameter_types: vec![param.clone(); required + 1],
                variadic: true,
                nominal_return: None,
                aliased: Vec::new(),
            };
            vec![form(&TypeExpr::Int, &TypeExpr::Int), form(&number, &number)]
        };
        self.replace_function_signatures("add".to_string(), math_sigs(0));
        self.replace_function_signatures("::hot::math/add".to_string(), math_sigs(0));
        self.replace_function_signatures("sub".to_string(), math_sigs(1));
        self.replace_function_signatures("::hot::math/sub".to_string(), math_sigs(1));

        // String/Vec/Bytes concat is variadic (min 2 args: two parameters and
        // a rest one). The actual stdlib signature accepts Vec | Str | Bytes
        // uniformly across all positions; we use Any here so we don't reject
        // legitimate calls just because we lost the precise overload.
        self.replace_function_signatures(
            "concat".to_string(),
            vec![FunctionSignature {
                return_type: TypeExpr::Any,
                parameter_types: vec![TypeExpr::Any, TypeExpr::Any, TypeExpr::Any],
                variadic: true,
                nominal_return: None,
                aliased: Vec::new(),
            }],
        );

        // Type checking functions
        self.replace_function_signatures(
            "is-int".to_string(),
            vec![FunctionSignature {
                return_type: TypeExpr::Bool,
                parameter_types: vec![TypeExpr::Any], // Can check any type
                variadic: false,
                nominal_return: None,
                aliased: Vec::new(),
            }],
        );

        // Test functions
        // assert-eq has 2-arg (expected, actual) and 3-arg (expected, actual, msg) arities
        self.replace_function_signatures(
            "assert-eq".to_string(),
            vec![
                FunctionSignature {
                    return_type: TypeExpr::Bool,
                    parameter_types: vec![TypeExpr::Any, TypeExpr::Any],
                    variadic: false,
                    nominal_return: None,
                    aliased: Vec::new(),
                },
                FunctionSignature {
                    return_type: TypeExpr::Bool,
                    parameter_types: vec![TypeExpr::Any, TypeExpr::Any, TypeExpr::Str],
                    variadic: false,
                    nominal_return: None,
                    aliased: Vec::new(),
                },
            ],
        );

        // Boolean functions - support both 2-arg and 3-arg arities
        self.replace_function_signatures(
            "if".to_string(),
            vec![
                FunctionSignature {
                    return_type: TypeExpr::Any, // Can return any type based on branches
                    parameter_types: vec![TypeExpr::Any, TypeExpr::Any], // (pred, then)
                    variadic: false,
                    nominal_return: None,
                    aliased: Vec::new(),
                },
                FunctionSignature {
                    return_type: TypeExpr::Any, // Can return any type based on branches
                    parameter_types: vec![TypeExpr::Any, TypeExpr::Any, TypeExpr::Any], // (pred, then, else)
                    variadic: false,
                    nominal_return: None,
                    aliased: Vec::new(),
                },
            ],
        );
    }

    fn add_builtin_types(&mut self) {
        // Add core types from hot-std
        let core_types = vec![
            "Int",
            "Dec",
            "Str",
            "Bool",
            "Vec",
            "Map",
            "Bytes",
            "Byte",
            "Null",
            "Any",
            "Namespace",
            "Var",
            "Fn",
            "Result",
            "Uuid",
        ];

        for type_name in core_types {
            self.types
                .insert(type_name.to_string(), TypeDefinition::default());
        }
    }

    /// Bind `name` in the topmost (innermost) scope.
    pub fn add_variable(&mut self, name: String, type_expr: TypeExpr) {
        let top = self
            .scopes
            .last_mut()
            .expect("TypeContext always has at least one scope");
        if let Some(params) = self.param_names.last_mut() {
            params.remove(&name);
        }
        if let Some(types) = self.type_names.last_mut() {
            types.remove(&name);
        }
        top.insert(name, type_expr);
    }

    /// Give `name` another type where it is bound, which says nothing about
    /// how it is bound. Returns the type it had, or `None` for no such name.
    pub fn replace_variable_type(&mut self, name: &str, type_expr: TypeExpr) -> Option<TypeExpr> {
        self.scopes
            .iter_mut()
            .rev()
            .find_map(|scope| scope.get_mut(name))
            .map(|bound| std::mem::replace(bound, type_expr))
    }

    /// Bind `name` in the topmost scope to the type a declaration there
    /// gives it (`Pt type { .. }` in a body).
    pub fn add_type_name(&mut self, name: String, type_expr: TypeExpr) {
        self.add_variable(name.clone(), type_expr);
        if let Some(types) = self.type_names.last_mut() {
            types.insert(name);
        }
    }

    /// Snapshot the current binding for `name` from the topmost scope.
    /// Used by per-arity body walkers that don't push a fresh scope.
    pub fn snapshot_variable(&self, name: &str) -> Option<TypeExpr> {
        self.scopes
            .last()
            .and_then(|scope| scope.get(name))
            .cloned()
    }

    /// Remove a variable binding from the topmost scope.
    pub fn remove_variable(&mut self, name: &str) {
        if let Some(top) = self.scopes.last_mut() {
            top.remove(name);
        }
    }

    /// Replace the active set of namespace aliases (call when entering a namespace).
    pub fn set_current_aliases(&mut self, aliases: AHashMap<String, String>) {
        self.current_aliases = aliases;
    }

    pub fn current_aliases_ref(&self) -> &AHashMap<String, String> {
        &self.current_aliases
    }

    /// Look up a namespace alias to its canonical form, e.g. "::ctx" -> "::hot::ctx".
    pub fn resolve_alias(&self, alias: &str) -> Option<&String> {
        self.current_aliases.get(alias)
    }

    pub fn add_function(&mut self, name: String, signature: FunctionSignature) {
        Arc::make_mut(self.functions.entry(name).or_default()).push(signature);
    }

    pub fn replace_function_signatures(
        &mut self,
        name: String,
        signatures: Vec<FunctionSignature>,
    ) {
        self.functions.insert(name, Arc::new(signatures));
    }

    pub fn add_type(&mut self, name: String, type_def: TypeDefinition) {
        self.types.insert(name, type_def);
    }

    /// Mark `name`, bound in the topmost scope, as a lazy parameter.
    pub fn mark_lazy_param(&mut self, name: &str) {
        if let Some(top) = self.lazy_names.last_mut() {
            top.insert(name.to_string());
        }
    }

    /// Bind `name` in the topmost scope as a parameter of the function or
    /// lambda being checked.
    pub fn add_parameter(&mut self, name: String, type_expr: TypeExpr) {
        self.add_variable(name.clone(), type_expr);
        if let Some(params) = self.param_names.last_mut() {
            params.insert(name);
        }
    }

    /// The declared type of `name`, when it names a parameter and no binding
    /// shadows it. Lazy parameters hold a thunk, so they don't count.
    pub fn get_parameter_type(&self, name: &str) -> Option<&TypeExpr> {
        for ((scope, params), lazy) in self
            .scopes
            .iter()
            .zip(&self.param_names)
            .zip(&self.lazy_names)
            .rev()
        {
            if let Some(ty) = scope.get(name) {
                return (params.contains(name) && !lazy.contains(name)).then_some(ty);
            }
        }
        None
    }

    /// Whether `name` is bound by a function or lambda body (a parameter or
    /// local binding, not a namespace-level var), so it shadows any function
    /// of the same name. Lazy parameters do not shadow, and neither does the
    /// name of a type the body declares: it is that type.
    pub fn is_shadowing_local(&self, name: &str) -> bool {
        for ((scope, lazy), types) in self
            .scopes
            .iter()
            .zip(&self.lazy_names)
            .zip(&self.type_names)
            .skip(1)
            .rev()
        {
            if scope.contains_key(name) {
                return !lazy.contains(name) && !types.contains(name);
            }
        }
        false
    }

    /// Walk the lexical scope stack innermost-out.
    pub fn get_variable_type(&self, name: &str) -> Option<&TypeExpr> {
        for scope in self.scopes.iter().rev() {
            if let Some(t) = scope.get(name) {
                return Some(t);
            }
        }
        None
    }

    pub fn get_function_signature(&self, name: &str) -> Option<&Vec<FunctionSignature>> {
        self.functions.get(name).map(|signatures| &**signatures)
    }

    /// `name`'s signatures, shared.
    pub fn function_signatures(&self, name: &str) -> Option<Arc<Vec<FunctionSignature>>> {
        self.functions.get(name).cloned()
    }

    pub fn get_type_definition(&self, name: &str) -> Option<&TypeDefinition> {
        self.types.get(name)
    }

    pub fn get_implementations(&self, target_type: &str) -> Option<&Vec<Implementation>> {
        self.implementations.get(target_type)
    }
}

/// Type checker for Hot programs
/// A top-level variable whose inferred type depended on a qualified variable
/// that was not resolved when it was first visited.
struct DeferredVariable {
    ns: String,
    qualified: String,
    var: Var,
    value: Value,
}

/// A value known to be an enum variant whose payload isn't a record, so it
/// can't be read through the variant: an arm has to bind it.
struct PlainVariant {
    /// The variant's type, as `Named` holds it: `::ns/Enum.Variant`.
    type_name: String,
    /// `Enum.Variant`, for diagnostics.
    display: String,
    payload: TypeExpr,
}

/// The namespaces declaring a type of each short name (see
/// `TypeChecker::is_foreign_top_level_type`).
type ShortTypeNamespaces = AHashMap<String, Vec<String>>;

/// Lazy-parameter masks seen per (function, parameter count, variadic).
type LazyMasks<'a> = AHashMap<(&'a str, usize, bool), Vec<Vec<bool>>>;

/// How specifically a parameter takes its argument, as the VM's
/// `overload_param_rank` ranks it; lower is more specific. The VM ranks a
/// refinement or literal union the argument satisfies ahead of these; the
/// checker reads those types as their base, so it ranks them as the base.
const RANK_EXACT: u32 = 1;
/// A union or nullable type naming the argument's type, a record at `Map`,
/// a plain Map at a record.
const RANK_LOOSE: u32 = 2;
/// A type the parameter converts the argument to (`Int` at `Dec`).
const RANK_CONVERT: u32 = 3;
const RANK_ANY: u32 = 4;
/// A declared name nothing resolves: it may stand for any value. The VM
/// counts it as `Any` in an overload's rank.
const RANK_UNKNOWN: u32 = RANK_ANY;
/// The argument reaches the parameter only through an arrow, which
/// outweighs any number of parameters that take theirs as they are.
const RANK_ARROW: u32 = 1 << 16;

/// One argument a constructor call passes: written, or piped in.
struct PassedArg<'a> {
    /// The argument as written, when it is known.
    value: Option<&'a Value>,
    ty: TypeExpr,
    src: Option<&'a Source>,
}

/// How an overload takes a call's arguments.
#[derive(Clone, Copy)]
struct SignatureFit {
    /// Summed rank over the parameters.
    rank: u32,
    /// Every parameter declares its argument's own type.
    own_types: bool,
}

/// The overloads that take a call (see `TypeChecker::choose_signature`).
struct SignatureChoice<'a> {
    accepting: Vec<&'a FunctionSignature>,
    /// The one the VM runs, when the argument types tell.
    chosen: Option<&'a FunctionSignature>,
    ambiguous: bool,
    /// The overloads that may run, when the value's tag decides and the
    /// argument types don't tell it.
    by_tag: Option<Vec<&'a FunctionSignature>>,
}

/// The implicit subject of a `fn match` / `fn match-all` body: the
/// function's first parameter.
struct FnMatchSubject {
    /// The parameter's name, which each arm narrows as a standalone
    /// `match` narrows its subject variable.
    name: Option<String>,
    /// The parameter's declared type, which exhaustiveness is checked
    /// against. `None` when the function has no parameters.
    ty: Option<TypeExpr>,
}

pub struct TypeChecker {
    context: TypeContext,
    errors: CompilerErrors,
    current_file: Option<PathBuf>,
    /// Track if we're inside a pipe flow (for adjusting arity checks)
    in_pipe_flow: bool,
    /// Fully-qualified type registry: `::ns/Name` → resolved `TypeExpr`.
    ///
    /// Built-in primitives declared in `::hot::type` map to their primitive
    /// `TypeExpr` (e.g. `::hot::type/Str` → `TypeExpr::Str`); user types map to
    /// `TypeExpr::Named("::ns/Name")`. This mirrors how the compiler/VM treats
    /// types — they're variables holding `Value::TypeDef`, looked up by
    /// fully-qualified name.
    qualified_types: AHashMap<String, TypeExpr>,
    /// The namespaces the program holds. A qualified type name counts as
    /// missing only in one of these, so a check of part of a program, with
    /// no dependencies loaded, stays permissive.
    held_namespaces: AHashSet<String>,
    /// Every top-level name in those namespaces, as `::ns/name`.
    declared_names: AHashSet<String>,
    /// Qualified names of the types that declare a constructor of their own.
    custom_constructors: AHashSet<String>,
    /// The constructors those types declare, by qualified type name, for
    /// checking calls against them.
    custom_constructor_defs: AHashMap<String, Vec<FnDef>>,
    /// The parameter count of each function declared in a body, or in a
    /// block at the top of a namespace, with one signature that isn't
    /// variadic, by the name the declaration has there (`sq@f`): the one
    /// count a call of it can pass.
    local_fixed_arities: AHashMap<String, usize>,
    /// Var imports of a type (`::c/Port` for `Port ::a/Port` in `::c`) →
    /// what the type they name resolves to. Kept apart from
    /// `qualified_types`, which holds only the types declared in each
    /// namespace.
    type_imports: AHashMap<String, TypeExpr>,
    /// Var imports by name (`::c/Port` → `::a/Port`), of types or anything else.
    import_targets: AHashMap<String, String>,
    /// Aliases waiting for `resolve_alias_bases`, by qualified name.
    alias_bases: AHashMap<String, AliasBase>,
    /// The aliases that a `where` refines, or whose base names one that is,
    /// by qualified name: a binding, field or return value of one is checked
    /// at run time as a parameter is.
    refinements: AHashSet<String>,
    /// Short name → fully-qualified name for any type declared with `core: true`
    /// metadata. Lets unqualified references like `Account` resolve when the
    /// declaration lives in another namespace, the same way the compiler
    /// auto-imports core variables.
    core_types: AHashMap<String, String>,
    /// Registered `(source_type, target_type)` coercion implementations,
    /// keyed by **fully-qualified** type names so that two distinct types
    /// in different namespaces sharing a short name (e.g. each module's
    /// own `Account`) produce independent registry entries. Populated from
    /// `Value::TypeImplementation` namespace vars and from
    /// `TypeDef.implementations` via [`Self::register_implementation`],
    /// which routes both source and target through [`Self::resolve_to_fqn`]
    /// before insertion.
    ///
    /// Dotted variant targets (`Source -> Enum.Variant`) are stored with
    /// the enum part fully-qualified (`::ns/Enum.Variant`); call sites
    /// that need the enum's short name strip the FQN with
    /// [`Self::short_type_name`].
    ///
    /// User-facing diagnostics (`ambiguous-type-implementation`,
    /// `missing-type-implementation`) shorten the keys back to short form
    /// so error messages preserve the surface syntax users wrote.
    impl_registry: AHashSet<(String, String)>,
    /// First-seen source location for each registered coercion. Used to
    /// produce a useful "duplicate implementation" diagnostic that cites
    /// both declarations when a second arrow with the same
    /// `(source, target)` short-name pair is encountered.
    impl_locations: AHashMap<(String, String), Option<ErrorLocation>>,
    /// Each arrow to an enum variant (`Bird -> Animal.Bird`), with the
    /// namespace declaring it, checked against its enum once every
    /// namespace is registered (see `check_variant_arrows`).
    variant_arrows: Vec<((String, String), String)>,
    /// `(source, enum)` for each arrow from `source` to a variant of
    /// `enum`, so `coercion_available` needn't scan every arrow.
    arrows_into_enums: AHashSet<(String, String)>,
    /// The types arrows run from, and those they run to.
    arrow_sources: AHashSet<String>,
    arrow_targets: AHashSet<String>,
    /// How each hidden inline-refinement type (`$Where-…`) reads in source,
    /// so diagnostics show `Int where gt(%, 0)` instead of its hidden name.
    refinement_displays: AHashMap<String, String>,
    /// Fully-qualified variable registry: `::ns/var-name` → inferred `TypeExpr`.
    ///
    /// Populated by the pre-pass in `check_program` so that a `Ref::Ns`
    /// reference (e.g. `::a/api-url`) and var imports (`local ::a/api-url`)
    /// can recover the imported variable's type rather than falling back to
    /// `Any`. Mirrors how the compiler/VM looks up variables in
    /// `NamespaceRegistry`.
    qualified_variables: AHashMap<String, TypeExpr>,
    /// Fully-qualified name (`::ns/fn`) → that function's arities and
    /// declared return types, or the function a var import names.
    /// Populated by the qualified-variable pre-pass so a `match` on a call
    /// is checked against the callee's declared return type (see
    /// `declared_call_return_type`).
    declared_functions: AHashMap<String, DeclaredFunction>,
    /// Namespace → its alias map (`::ctx` → `::hot::ctx`), for resolving a
    /// declaration's annotations as its own namespace does.
    namespace_aliases: AHashMap<String, AHashMap<String, String>>,
    /// Set by `shallow_infer_top_level_type` when an inference consulted a
    /// qualified variable that is not resolved yet. Drives the worklist in
    /// `check_program`: only variables blocked on something unresolved can
    /// change on a later pass.
    pending_dependency: std::cell::Cell<bool>,
    /// Short name → list of fully-qualified names for any variable declared
    /// with `core: true` metadata. Multiple entries are common for function
    /// aliases (e.g. `length` is `core: true` in both `::hot::coll` and
    /// `::hot::str`); we collect them all so the function-call path can union
    /// every available signature when the type checker resolves an
    /// auto-imported call.
    core_variables: AHashMap<String, Vec<String>>,
    /// Depth counter: how many fn / lambda bodies we are currently inside.
    ///
    /// While > 0, an argument `type-mismatch` is reported only for a
    /// definite argument (see `is_definite_argument`): a literal, a value
    /// of a declared record, enum or variant type, or a parameter declared
    /// with a scalar type. Other inferred types have known gaps (Union vs
    /// Union compatibility, dot-access value typing, generic-aware
    /// annotation parsing) that would produce false positives. A call is
    /// reported only when a definite argument rules out every overload
    /// (see `validate_function_call_arguments`). `arity-mismatch` errors
    /// are always emitted. Top-level expressions get the full check.
    in_fn_body: u32,
    /// Names a match arm binds to the payload of the variant it matched,
    /// which the value reads through (`Order.Draft => { order.sku }`). The
    /// value is still the variant, so its type isn't definite.
    read_through_names: Vec<String>,
    /// Stack of `fn match` subjects. Pushed when we descend into the body
    /// of a `fn match (s: T) { ... }` or `fn match-all` (the subject is
    /// the first parameter); popped on exit. The arms inside the body
    /// consult the top of the stack: their bodies are walked with the
    /// subject's name narrowed per arm, and a `fn match` enforces
    /// exhaustiveness against `T`'s enum definition. An entry without a
    /// type means the subject type couldn't be determined — exhaustiveness
    /// is then skipped rather than raising spurious errors.
    match_subject_stack: Vec<FnMatchSubject>,
    /// Fully-qualified name (`::ns/name`) → optional custom note for every
    /// definition declared with `meta { deprecated: true }` or
    /// `meta { deprecated: "note" }`. Populated during the qualified-variable
    /// pre-pass and consulted at call sites to emit `deprecated-usage`
    /// warnings.
    deprecated_defs: AHashMap<String, Option<String>>,
    /// Fully-qualified name (`::ns/name`) of the top-level definition whose
    /// body is currently being checked, if any. Used to suppress
    /// `deprecated-usage` warnings for a deprecated function's references to
    /// itself (e.g. one arity delegating to another), which would otherwise
    /// flag the stdlib definition site and surface on every downstream user.
    current_def: Option<String>,
    /// The local name a function defined inside a body is bound to, while
    /// that function is checked (`g fn (...)` in `outer`'s body).
    nested_fn_name: Option<(String, Option<Source>)>,
    /// The qualified type whose custom constructors are being checked.
    /// Inside them, a call of the type is its default constructor.
    constructing_type: Option<String>,
    /// Source of the definition named by `current_def`, used as the warning
    /// location for diagnostics (like return-annotation mismatches) that
    /// have no more precise source of their own. Warnings without a
    /// project-file location are dropped by the check pipeline's project
    /// scoping, so a definition-site fallback keeps them visible.
    current_def_src: Option<Source>,
    /// Type of the value a pipe passes to the stage being walked. Only that
    /// stage's call takes it, not the calls in its arguments.
    piped_type: Option<TypeExpr>,
    /// The literal a pipe starts with (`"abc" |> f()`), while its first
    /// stage is walked: its type is exact, as a literal argument's is.
    piped_head: Option<Value>,
    /// While a namespace's top-level bindings are checked: the position of
    /// the binding being checked, and where each name is first bound. A
    /// top-level expression runs in order, so it can't read a name bound
    /// after it.
    top_level_position: Option<(usize, AHashMap<String, usize>)>,
    /// Where each variant type (`::ns/Enum.Variant`) was last read by name.
    /// A use found later, such as in the type a body returns, reports there.
    variant_reads: AHashMap<String, Source>,
    /// Counts changes to the registries an annotation resolves against
    /// (`qualified_types`, `custom_constructors`, `core_types`,
    /// `type_imports`). Every write to one of them bumps it,
    /// which retires `annotation_scratch`.
    registry_generation: u64,
    /// Annotations already parsed by [`Self::parse_type_annotation_pure`],
    /// with the checker that parses them.
    annotation_scratch: std::cell::RefCell<Option<AnnotationScratch>>,
    /// Steps the current comparison of two types took (see
    /// [`MAX_COMPARE_STEPS`]).
    compare_steps: std::cell::Cell<u32>,
    /// The namespaces outside `::hot::type` that declare a top-level type of
    /// each short name, as `qualified_types` held them at the generation
    /// noted (see `is_foreign_top_level_type`).
    short_type_namespaces: std::cell::RefCell<Option<(u64, ShortTypeNamespaces)>>,
}

/// A checker holding a copy of the type registries, and the annotations it
/// has parsed. Valid for one `registry_generation`.
struct AnnotationScratch {
    generation: u64,
    checker: Box<TypeChecker>,
    /// The namespace `checker` is set to read annotations in.
    namespace: Option<String>,
    /// Namespace → annotation → what it resolves to there.
    parsed: AHashMap<String, AHashMap<String, TypeExpr>>,
}

impl Default for TypeChecker {
    fn default() -> Self {
        Self::new()
    }
}

impl TypeChecker {
    pub fn new() -> Self {
        Self {
            context: TypeContext::new(),
            errors: CompilerErrors::new(),
            current_file: None,
            in_pipe_flow: false,
            qualified_types: AHashMap::new(),
            held_namespaces: AHashSet::new(),
            declared_names: AHashSet::new(),
            custom_constructors: AHashSet::new(),
            custom_constructor_defs: AHashMap::new(),
            local_fixed_arities: AHashMap::new(),
            type_imports: AHashMap::new(),
            import_targets: AHashMap::new(),
            alias_bases: AHashMap::new(),
            refinements: AHashSet::new(),
            core_types: AHashMap::new(),
            impl_registry: AHashSet::new(),
            impl_locations: AHashMap::new(),
            variant_arrows: Vec::new(),
            arrows_into_enums: AHashSet::new(),
            arrow_sources: AHashSet::new(),
            arrow_targets: AHashSet::new(),
            refinement_displays: AHashMap::new(),
            qualified_variables: AHashMap::new(),
            declared_functions: AHashMap::new(),
            namespace_aliases: AHashMap::new(),
            pending_dependency: std::cell::Cell::new(false),
            core_variables: AHashMap::new(),
            in_fn_body: 0,
            read_through_names: Vec::new(),
            match_subject_stack: Vec::new(),
            deprecated_defs: AHashMap::new(),
            current_def: None,
            nested_fn_name: None,
            constructing_type: None,
            current_def_src: None,
            piped_type: None,
            piped_head: None,
            top_level_position: None,
            variant_reads: AHashMap::new(),
            registry_generation: 0,
            annotation_scratch: std::cell::RefCell::new(None),
            compare_steps: std::cell::Cell::new(0),
            short_type_namespaces: std::cell::RefCell::new(None),
        }
    }

    /// Inspect a definition's `meta` for a `deprecated` flag.
    ///
    /// Returns `None` when not deprecated, `Some(None)` for a bare
    /// `deprecated: true`, and `Some(Some(note))` for `deprecated: "note"`
    /// (a custom migration message surfaced in the diagnostic).
    fn deprecated_meta_note(var: &Var) -> Option<Option<String>> {
        let meta = var.meta.as_ref()?;
        if let Val::Map(map) = &meta.val {
            for (key, value) in map.iter() {
                if let Val::Str(key_str) = key
                    && &**key_str == "deprecated"
                {
                    return match value {
                        Val::Bool(true) => Some(None),
                        Val::Str(s) => Some(Some((**s).to_string())),
                        _ => None,
                    };
                }
            }
        }
        None
    }

    /// Resolve a call's `lookup_name` to the matched deprecated definition if
    /// the callee was declared deprecated. Returns the resolved definition key
    /// (the `::ns/name` form stored in `deprecated_defs`) alongside its
    /// optional custom note. Checks the already-qualified form, the
    /// current-namespace-local form, and core auto-imported exports (which is
    /// how a bare `try-call(...)` resolves to `::hot::lang/try-call`).
    ///
    /// Returning the matched key lets callers suppress self-references: a
    /// deprecated function's own body may call itself (e.g. one arity
    /// delegating to another), and we don't want to warn on the definition.
    fn lookup_deprecated_note(&self, lookup_name: &str) -> Option<(String, Option<String>)> {
        if let Some(note) = self.deprecated_defs.get(lookup_name) {
            return Some((lookup_name.to_string(), note.clone()));
        }
        let qualified = format!("{}/{}", self.context.current_namespace, lookup_name);
        if let Some(note) = self.deprecated_defs.get(&qualified) {
            return Some((qualified, note.clone()));
        }
        if let Some(qualifieds) = self.core_variables.get(lookup_name) {
            for q in qualifieds {
                if let Some(note) = self.deprecated_defs.get(q) {
                    return Some((q.clone(), note.clone()));
                }
            }
        }
        None
    }

    /// Drain non-fatal warnings collected during `check_program` into a
    /// self-contained `CompilerErrors` (warnings + the source cache needed to
    /// render them). Errors are left untouched.
    pub fn take_warnings(&mut self) -> CompilerErrors {
        let mut out = CompilerErrors::new();
        out.warnings = std::mem::take(&mut self.errors.warnings);
        out.source_cache = self.errors.source_cache.clone();
        out
    }

    /// Convert AST Source to ErrorLocation for error reporting
    fn source_to_error_location(&self, source: &Source) -> ErrorLocation {
        ErrorLocation {
            line: source.line,
            column: source.column,
            position: source.position,
            length: source.length,
            file: source
                .file
                .as_ref()
                .map(PathBuf::from)
                .or_else(|| self.current_file.clone()),
        }
    }

    pub fn set_source_info(&mut self, file: Option<PathBuf>, content: Option<String>) {
        self.current_file = file.clone();
        if let (Some(f), Some(c)) = (file, content) {
            self.errors.add_source(f.display().to_string(), c);
        }
    }

    /// Add a source file for error reporting
    pub fn add_source_file(&mut self, file_path: PathBuf, content: String) {
        self.errors
            .add_source(file_path.display().to_string(), content);
    }

    /// Create an error location by searching for the type name in source files
    fn create_error_location_for_type(&self, type_name: &str) -> Option<ErrorLocation> {
        // The source holds a body's type by the name it is written with.
        let type_name = local_names::written_name(type_name);
        // Search the current file first, then the others in a fixed order:
        // the cache is a hash map, and its order changes from run to run.
        let current = self.current_file.as_ref().map(|f| f.display().to_string());
        let mut files: Vec<(&String, &String)> = self.errors.source_cache.iter().collect();
        files.sort_by(|a, b| {
            (Some(a.0) != current.as_ref(), a.0).cmp(&(Some(b.0) != current.as_ref(), b.0))
        });
        for (file_path_str, content) in files {
            if let Some(position) = content.find(type_name) {
                let (line, column) = self.calculate_line_column(content, position);
                return Some(ErrorLocation {
                    line,
                    column,
                    position,
                    length: type_name.len(),
                    file: Some(PathBuf::from(file_path_str)),
                });
            }
        }

        // Fallback to current file if available
        self.current_file.as_ref().map(|file| ErrorLocation {
            line: 1,
            column: 1,
            position: 0,
            length: type_name.len(),
            file: Some(file.clone()),
        })
    }

    /// Create an error location by searching for function call patterns
    fn create_error_location_for_function_call(&self, func_name: &str) -> Option<ErrorLocation> {
        // The source holds a body's declaration by its written name.
        let func_name = local_names::written_name(func_name);
        // Search for function call patterns like "func_name(" in source files
        let call_pattern = format!("{} ", func_name); // Look for "add " pattern
        let paren_pattern = format!("{}(", func_name); // Look for "add(" pattern

        // Prioritize files that are likely to be user code (not in pkg directories)
        let mut user_files = Vec::new();
        let mut pkg_files = Vec::new();

        for (file_path_str, content) in &self.errors.source_cache {
            if file_path_str.contains("/pkg/") {
                pkg_files.push((file_path_str, content));
            } else {
                user_files.push((file_path_str, content));
            }
        }

        // Search user files first, then pkg files
        for files in [user_files, pkg_files] {
            for (file_path_str, content) in files {
                // Try both patterns
                for pattern in [&call_pattern, &paren_pattern] {
                    if let Some(position) = content.find(pattern) {
                        let (line, column) = self.calculate_line_column(content, position);
                        return Some(ErrorLocation {
                            line,
                            column,
                            position,
                            length: func_name.len(),
                            file: Some(PathBuf::from(file_path_str)),
                        });
                    }
                }
            }
        }

        // Fallback to current file if available
        self.current_file.as_ref().map(|file| ErrorLocation {
            line: 1,
            column: 1,
            position: 0,
            length: func_name.len(),
            file: Some(file.clone()),
        })
    }

    /// Calculate line and column from position in source
    fn calculate_line_column(&self, source: &str, position: usize) -> (usize, usize) {
        let mut line = 1;
        let mut column = 1;

        for (i, ch) in source.char_indices() {
            if i >= position {
                break;
            }
            if ch == '\n' {
                line += 1;
                column = 1;
            } else {
                column += 1;
            }
        }

        (line, column)
    }

    pub fn check_program(&mut self, program: &Program) -> CompilerResult<()> {
        tracing::debug!("TypeChecker: Starting type checking");

        // First pass: collect all type names from the program
        self.collect_known_types(program);
        self.warn_duplicate_core_types(program);

        // Second pass: collect cross-namespace variable types so that
        // `Ref::Ns` references and var imports resolve to a real type instead
        // of falling back to `Any`. Mirrors how the compiler/VM resolve
        // `::ns/var` against the namespace registry.
        //
        // We iterate to a fixed point so chains like
        //     ::a x: Str "hi"
        //     ::b y ::a/x          // depends on ::a/x
        //     ::c z ::b/y          // depends on ::b/y
        // converge regardless of namespace iteration order.
        //
        // Only variables blocked on an unresolved qualified reference can
        // change on a later pass, so the first full scan reports them and
        // subsequent rounds revisit just those. Two things this fixes over
        // re-scanning the whole program until the map stops growing:
        //
        //  * cost — the old loop always paid one extra full scan purely to
        //    observe that nothing changed (~493ms of a 983ms type check on a
        //    large project);
        //  * correctness — a pass can refine a type (`Any` -> `Str`) without
        //    adding a key, so a length comparison could stop before the
        //    deepest link in a chain resolved.
        let mut deferred = self.collect_qualified_variables(program);

        // Alias maps are per-namespace and constant across rounds; building
        // them once keeps re-inference linear in the number of deferred
        // entries rather than rescanning every namespace for each one.
        let alias_maps = std::mem::take(&mut self.namespace_aliases);

        // Bound the rounds by the number of variables that were deferred.
        //
        // A dependency chain among D deferred variables is at most D links
        // long, so D rounds can never truncate legitimate work — unlike the
        // fixed cap this replaced, which silently left longer chains typed
        // `Any`. The bound exists only to guarantee termination: `progressed`
        // is set whenever *any* entry's inferred type differs from the stored
        // one, and a blocked entry stays on the worklist, so a pair of
        // mutually dependent variables whose inferred types alternate would
        // otherwise spin forever and hang the compiler. I could not construct
        // such a program, which is precisely why the loop should not depend on
        // my failing to.
        let max_rounds = deferred.len().saturating_add(1);
        let mut reached_fixed_point = deferred.is_empty();
        for _ in 0..max_rounds {
            if deferred.is_empty() {
                reached_fixed_point = true;
                break;
            }
            let mut progressed = false;
            let mut still_deferred = Vec::with_capacity(deferred.len());
            for entry in deferred {
                let (inferred, blocked) = self.reinfer_deferred(&entry, &alias_maps);
                if !matches!(inferred, TypeExpr::Any)
                    && self.qualified_variables.get(&entry.qualified) != Some(&inferred)
                {
                    self.qualified_variables
                        .insert(entry.qualified.clone(), inferred);
                    progressed = true;
                }
                if blocked {
                    still_deferred.push(entry);
                }
            }
            deferred = still_deferred;

            // No refinement this round means the remaining entries are blocked
            // on something genuinely unresolvable (a cycle, or a reference to
            // a variable that does not exist).
            if !progressed {
                reached_fixed_point = true;
                break;
            }
        }
        if !reached_fixed_point && !deferred.is_empty() {
            let remaining = deferred.len();
            let mut affected_variables: Vec<String> = deferred
                .iter()
                .take(16)
                .map(|entry| entry.qualified.clone())
                .collect();
            if remaining > affected_variables.len() {
                affected_variables.push(format!(
                    "... ({} more)",
                    remaining - affected_variables.len()
                ));
            }
            self.errors.add(CompilerError::TypeInferenceDidNotConverge {
                variables: affected_variables,
                location: None,
            });
        }
        self.namespace_aliases = alias_maps;
        // Refresh type metadata now that top-level alias variables have been
        // inferred. Struct fields can legally use namespace-local aliases such
        // as `Session ::ai::session/Session` followed by `session: Session`;
        // resolving those fields before the alias pass would leave a bare short
        // name that can collide with unrelated packages in aggregate projects.
        self.collect_known_types(program);
        tracing::debug!(
            "TypeChecker: Discovered {} qualified variables ({} core)",
            self.qualified_variables.len(),
            self.core_variables.len(),
        );

        self.register_all_function_signatures(program);
        for (_ns_path, namespace) in &program.namespaces {
            self.check_namespace(namespace)?;
        }

        if self.errors.is_empty() {
            tracing::debug!("TypeChecker: All type checks passed");
            Ok(())
        } else {
            tracing::debug!("TypeChecker: Found {} type errors", self.errors.len());
            Err(self.errors.clone())
        }
    }

    /// Best-effort expression inference for editor features. This intentionally
    /// reuses the checker state built by `check_program` so LSP field completion
    /// sees the same row-preserved record shapes as diagnostics.
    pub fn infer_value_type_for_lsp(&mut self, value: &Value) -> TypeExpr {
        self.infer_value_type(value)
    }

    /// Warn when a type is declared `core: true` in more than one namespace.
    /// The last declaration wins everywhere, as in the runtime core
    /// registry, which silently overrides the earlier one. hot-std's own
    /// overrides (`::hot::exec/Failure` over `::hot::run/Failure`) are
    /// deliberate, so pairs inside `::hot::*` are left alone.
    fn warn_duplicate_core_types(&mut self, program: &Program) {
        let mut declared: AHashMap<String, String> = AHashMap::new();
        for (ns_path, namespace) in &program.namespaces {
            let ns = ns_path.to_string();
            for (var, value) in &namespace.scope.vars {
                if !matches!(value, Value::TypeDef(_))
                    || !CoreVariableRegistry::has_core_metadata(var)
                {
                    continue;
                }
                let name = var.sym.name().to_string();
                let Some(shadowed) = declared.insert(name.clone(), ns.clone()) else {
                    continue;
                };
                if shadowed == ns || (shadowed.starts_with("::hot::") && ns.starts_with("::hot::"))
                {
                    continue;
                }
                let location = var.src.as_ref().map(|s| self.source_to_error_location(s));
                self.errors.add_warning(CompilerError::DuplicateCoreName {
                    name,
                    shadowed,
                    winner: ns.clone(),
                    location,
                });
            }
        }
    }

    /// Collect all type names from the program for type resolution
    fn collect_known_types(&mut self, program: &Program) {
        self.refinement_displays =
            crate::lang::ast::inline_refinement_displays(program.namespaces.values());
        // First, as registering a type can already parse an annotation.
        // This runs twice per check: the second time finds every name held.
        let mut name = String::new();
        for (ns_path, namespace) in &program.namespaces {
            let ns_str = ns_path.to_string();
            for var in namespace.scope.vars.keys() {
                name.clear();
                name.push_str(&ns_str);
                name.push('/');
                name.push_str(var.sym.name());
                if !self.declared_names.contains(&name) {
                    self.declared_names.insert(name.clone());
                }
            }
            self.held_namespaces.insert(ns_str);
        }
        for (ns_path, namespace) in &program.namespaces {
            let ns_str = ns_path.to_string();
            self.namespace_aliases.insert(
                ns_str.clone(),
                namespace
                    .aliases
                    .iter()
                    .map(|(alias, target)| (alias.to_string(), target.to_string()))
                    .collect(),
            );
            for (var, value) in &namespace.scope.vars {
                // Top-level vars: keep the original (var, value) so we can read
                // `core: true` metadata off the var. Locally-declared types
                // inside fn bodies don't have a paired `Var` — they only carry
                // their own `TypeDef.name` — so they're handled separately.
                self.register_top_level_value(&ns_str, var, value);

                // Walk function/lambda/flow bodies for nested declarations.
                // Test files in particular often define helper types inside
                // `meta ["test"] fn () { ... }` bodies, and without this pass
                // those types resolve to "unknown" everywhere they're used.
                //
                // Skip the root visit (`walk_values` calls `visit(value)` first
                // before recursing): the root is the top-level value we just
                // registered above, and re-registering it as "nested" would
                // (a) double-account, and (b) trigger Policy-1 errors against
                // legitimate top-level open literal-union extensions.
                let mut is_root = true;
                // A body binds `Name type ...` as a reference to the name
                // just before the declaration, which carries its source.
                let mut last_ref: Option<&crate::lang::ast::VarRef> = None;
                walk_values(value, &mut |v| {
                    if is_root {
                        is_root = false;
                        return;
                    }
                    if let Value::Ref(Ref::Var(var_ref)) = v {
                        last_ref = Some(var_ref);
                    }
                    // Only a type declaration reads its source.
                    let Value::TypeDef(type_def) = v else {
                        self.register_nested_value(&ns_str, v, None);
                        return;
                    };
                    let src = match last_ref {
                        Some(var_ref) if var_ref.var.sym.name() == type_def.name.name() => {
                            var_ref.var.src.clone().or_else(|| var_ref.src.clone())
                        }
                        _ => None,
                    }
                    .or_else(|| var.src.clone());
                    self.register_nested_value(&ns_str, v, src.as_ref());
                });
            }
        }
        self.check_variant_arrows();
        self.enroll_arrow_variants();
        let imports = self.collect_var_imports(program);
        self.import_targets = imports.iter().cloned().collect();
        self.resolve_alias_bases();
        self.register_type_imports(imports);
        tracing::debug!(
            "TypeChecker: Discovered {} type definitions ({} core), {} implementations",
            self.qualified_types.len(),
            self.core_types.len(),
            self.impl_registry.len(),
        );
    }

    /// Report each arrow to a variant its closed enum doesn't declare
    /// (`Bird -> Animal.Bird` for `Animal enum { Dog, Cat }`): a closed enum's
    /// variants are those its declaration lists.
    fn check_variant_arrows(&mut self) {
        for (key, namespace) in std::mem::take(&mut self.variant_arrows) {
            let Some((enum_fqn, variant_name)) = key.1.split_once('.') else {
                continue;
            };
            let Some(td) = self.context.types.get(enum_fqn) else {
                continue;
            };
            if !td.is_enum || td.enum_is_open || td.variants.contains(variant_name) {
                continue;
            }
            self.errors.add(CompilerError::UnresolvedType {
                type_name: format!("{}.{}", Self::short_type_name(enum_fqn), variant_name),
                namespace,
                message: format!(
                    "`{}` is a closed enum, so an arrow can't add `{}`: declare the variant in \
                     it, or declare it `enum open`",
                    Self::short_type_name(enum_fqn),
                    variant_name
                ),
                location: self.impl_locations.get(&key).cloned().flatten(),
            });
        }
    }

    /// Enroll every `Source -> Enum.Variant` arrow's variant in its open
    /// enum, by qualified name. An arrow registered before its enum's
    /// namespace (`Compat -> ::reg/Provider.Compat` ahead of `::reg`) found
    /// no declaration to enroll in then.
    fn enroll_arrow_variants(&mut self) {
        let arrows: Vec<(String, String)> = self.impl_registry.iter().cloned().collect();
        for (source, target) in arrows {
            if let Some((enum_fqn, variant)) = target.split_once('.')
                && let Some(td) = self.context.types.get_mut(enum_fqn)
                && td.enum_is_open
            {
                td.variants.insert(variant.to_string());
                td.variant_payloads
                    .entry(variant.to_string())
                    .or_insert(source);
            }
        }
    }

    /// Every var import (`Port ::a/Port`), as its qualified name and target.
    /// A deep assignment (`cfg.port ::a/Port`) imports nothing.
    fn collect_var_imports(&self, program: &Program) -> Vec<(String, String)> {
        let mut imports = Vec::new();
        for (ns_path, namespace) in &program.namespaces {
            let ns_str = ns_path.to_string();
            let Some(alias_map) = self.namespace_aliases.get(&ns_str) else {
                continue;
            };
            for (var, value) in &namespace.scope.vars {
                if var.deep_set.is_some() || var.deep_path.is_some() {
                    continue;
                }
                if let Some(target) = Self::imported_function(value, alias_map) {
                    imports.push((format!("{}/{}", ns_str, var.sym.name()), target));
                }
            }
        }
        imports
    }

    /// Record each var import of a type in `type_imports`, so an annotation
    /// naming the import resolves as the full path does. An import of an
    /// import resolves on a later round.
    fn register_type_imports(&mut self, mut imports: Vec<(String, String)>) {
        loop {
            let before = imports.len();
            imports.retain(|(name, target)| {
                let resolved = self
                    .qualified_types
                    .get(target)
                    .or_else(|| self.type_imports.get(target))
                    .cloned();
                match resolved {
                    Some(resolved) => {
                        self.registry_generation += 1;
                        self.type_imports.insert(name.clone(), resolved);
                        false
                    }
                    None => true,
                }
            });
            if imports.len() == before {
                break;
            }
        }
    }

    /// Resolve each alias's base in the namespace that declares it, now that
    /// every name it could mention is registered. Reading `Money` as a bare
    /// name would leave it nominal while `Money(5.0)` is inferred as its base
    /// `Dec`, and would look it up wherever the alias happens to be used.
    fn resolve_alias_bases(&mut self) {
        let names: Vec<String> = self.alias_bases.keys().cloned().collect();
        for name in names {
            self.resolve_alias_base(&name);
        }
    }

    fn resolve_alias_base(&mut self, name: &str) {
        let Some(alias) = self.alias_bases.remove(name) else {
            return;
        };
        // A reference back to this alias, as in a recursive type, stays by
        // its full name.
        self.qualified_types
            .insert(name.to_string(), TypeExpr::Named(name.to_string()));
        let mut mentioned = Vec::new();
        Self::mentioned_types(&alias.base, &mut mentioned);
        let mut refined = alias.refined;
        for type_name in mentioned {
            let qualified = self.qualified_type_name(type_name, &alias.namespace);
            self.resolve_alias_base(&qualified);
            refined |= self.refinements.contains(&qualified);
        }
        if refined {
            self.refinements.insert(name.to_string());
        }
        let mut resolved = self.ast_type_to_type_expr_in_namespace(&alias.base, &alias.namespace);
        // Its values carry its tag, which an arrow or a constructor of its
        // own goes by. A refinement's values are plain, but an arrow into
        // one still builds it.
        let tagged = !alias.refined
            && (self.custom_constructors.contains(name) || self.arrow_sources.contains(name));
        if (tagged || self.arrow_targets.contains(name)) && Self::is_built_in(&resolved) {
            resolved = TypeExpr::Newtype(name.into(), Arc::new(resolved));
        }
        self.registry_generation += 1;
        self.qualified_types.insert(name.to_string(), resolved);
    }

    fn mentioned_types<'a>(expr: &'a crate::lang::ast::TypeExpr, names: &mut Vec<&'a str>) {
        use crate::lang::ast::TypeExpr as AstType;
        match expr {
            AstType::Simple(name) | AstType::Named(name) => names.push(name),
            AstType::Generic(_, parts) | AstType::Union(parts) => {
                for part in parts {
                    Self::mentioned_types(part, names);
                }
            }
            AstType::Optional(inner) => Self::mentioned_types(inner, names),
            AstType::Builtin(_) | AstType::Literal(_) | AstType::Any => {}
        }
    }

    /// The `qualified_types` key of `name` as written in `namespace`: through
    /// the namespace's aliases and var imports, then the core types.
    fn qualified_type_name(&self, name: &str, namespace: &str) -> String {
        let mut qualified = if let Some((prefix, short)) = name.rsplit_once('/') {
            let prefix = self
                .namespace_aliases
                .get(namespace)
                .and_then(|aliases| aliases.get(prefix))
                .map_or(prefix, String::as_str);
            format!("{prefix}/{short}")
        } else {
            let local = format!("{namespace}/{name}");
            if self.qualified_types.contains_key(&local) || self.import_targets.contains_key(&local)
            {
                local
            } else {
                self.core_types.get(name).cloned().unwrap_or(local)
            }
        };
        // Bounded, as imports can name each other.
        for _ in 0..self.import_targets.len() {
            match self.import_targets.get(&qualified) {
                Some(target) => qualified.clone_from(target),
                None => break,
            }
        }
        qualified
    }

    /// Walk every namespace and register the inferred type of each top-level
    /// variable in `qualified_variables`. This pre-pass exists so that
    /// `Ref::Ns(::a/api-url)` and var imports (`local-var ::a/api-url`) can
    /// recover the imported type, the same way the compiler/VM resolve those
    /// references at runtime.
    ///
    /// "Shallow" inference deliberately doesn't recurse into function /
    /// lambda bodies — those are walked later by `check_namespace` for
    /// type-mismatch checking. This pass only needs the *declared* types of
    /// top-level vars, which are cheap to determine and have no side effects.
    /// Full scan over every namespace. Returns the variables whose inference
    /// consulted something unresolved — the only ones a later pass can change.
    fn collect_qualified_variables(&mut self, program: &Program) -> Vec<DeferredVariable> {
        let mut deferred = Vec::new();
        for (ns_path, namespace) in &program.namespaces {
            let ns_str = ns_path.to_string();

            // Local namespace alias map for resolving aliased Ref::Ns values
            // referenced from var-import RHSs declared in this namespace.
            let mut alias_map: AHashMap<String, String> = AHashMap::new();
            for (alias, target) in &namespace.aliases {
                alias_map.insert(alias.to_string(), target.to_string());
            }

            for (var, value) in &namespace.scope.vars {
                let var_name = var.sym.name().to_string();
                let qualified = format!("{}/{}", ns_str, var_name);

                // A deep-path assignment (`ports[3] 5`, `m.b 2`) mutates an
                // existing binding; it does not redefine the root. Inferring
                // from the assigned value would clobber the root's recorded
                // type (Vec -> Int) and fail later collection calls with a
                // spurious mismatch.
                // The assignment still sets its path in the root's type:
                // `cfg.port 8080` makes `cfg.port` an Int.
                if var.deep_set.is_some() || var.deep_path.is_some() {
                    if let Some(path) = var.deep_set.as_ref().or(var.deep_path.as_ref())
                        && let Some(root) = self.qualified_variables.get(&qualified).cloned()
                    {
                        let assigned =
                            self.shallow_infer_top_level_type(var, value, &alias_map, &ns_str);
                        self.pending_dependency.set(false);
                        self.qualified_variables
                            .insert(qualified, Self::deep_set_type(&root, path, assigned));
                    }
                    continue;
                }

                if let Some(note) = Self::deprecated_meta_note(var) {
                    self.deprecated_defs.insert(qualified.clone(), note);
                }
                self.record_declared_function(&qualified, value, &alias_map, &ns_str);

                self.pending_dependency.set(false);
                let inferred = self.shallow_infer_top_level_type(var, value, &alias_map, &ns_str);
                if self.pending_dependency.get() {
                    deferred.push(DeferredVariable {
                        ns: ns_str.clone(),
                        qualified: qualified.clone(),
                        var: var.clone(),
                        value: value.clone(),
                    });
                }
                // The parser splits a function's repeated declarations
                // into several entries; one that tells nothing more keeps
                // what an earlier one told. Any other rebinding replaces
                // the value, so its type is the new value's, `Any`
                // included.
                let splits_a_function = matches!(value, Value::Fn(_))
                    || matches!(value, Value::MultipleValues(values)
                        if values.iter().any(|v| matches!(v, Value::Fn(_))));
                if !matches!(inferred, TypeExpr::Any)
                    || !self.qualified_variables.contains_key(&qualified)
                    || !splits_a_function
                {
                    self.qualified_variables.insert(qualified.clone(), inferred);
                }

                if CoreVariableRegistry::has_core_metadata(var) {
                    let entries = self.core_variables.entry(var_name).or_default();
                    if !entries.contains(&qualified) {
                        entries.push(qualified);
                    }
                }
            }
        }
        deferred
    }

    /// Re-infer one deferred variable. Returns the freshly inferred type and
    /// whether it is still blocked on an unresolved dependency.
    fn reinfer_deferred(
        &mut self,
        entry: &DeferredVariable,
        alias_maps: &AHashMap<String, AHashMap<String, String>>,
    ) -> (TypeExpr, bool) {
        static EMPTY: std::sync::LazyLock<AHashMap<String, String>> =
            std::sync::LazyLock::new(AHashMap::new);
        let alias_map = alias_maps.get(&entry.ns).unwrap_or(&EMPTY);

        self.pending_dependency.set(false);
        let inferred =
            self.shallow_infer_top_level_type(&entry.var, &entry.value, alias_map, &entry.ns);
        (inferred, self.pending_dependency.get())
    }

    /// Determine a top-level variable's type from its declaration without
    /// recursing into function/lambda bodies. Used by
    /// `collect_qualified_variables` and exposed as a small visible surface
    /// for cross-namespace lookups.
    fn shallow_infer_top_level_type(
        &self,
        var: &Var,
        value: &Value,
        alias_map: &AHashMap<String, String>,
        ns_str: &str,
    ) -> TypeExpr {
        let inferred = match value {
            Value::Val(val, type_annot) => {
                if let Some(annotation) = type_annot {
                    if (annotation == "Map" && matches!(val, Val::Map(_)))
                        || (annotation == "Vec" && matches!(val, Val::Vec(_)))
                    {
                        return self.apply_annotation_constraint_pure(
                            self.infer_val_type(val),
                            var.type_annotation.as_deref(),
                            ns_str,
                            alias_map,
                        );
                    }
                    self.parse_type_annotation_pure(annotation, ns_str, alias_map)
                } else {
                    self.infer_val_type(val)
                }
            }
            // A function of several arities is a plain `Fn`.
            Value::Fn(fn_defs) if fn_defs.len() > 1 => {
                self.parse_type_annotation_pure("Fn", ns_str, alias_map)
            }
            Value::Fn(fn_defs) => {
                if let Some(first) = fn_defs.first() {
                    let params: Vec<TypeExpr> = first
                        .args
                        .args
                        .iter()
                        .map(|arg| {
                            arg.type_annotation
                                .as_ref()
                                .map(|s| self.parse_type_annotation_pure(s, ns_str, alias_map))
                                .unwrap_or(TypeExpr::Any)
                        })
                        .collect();
                    let ret = first
                        .return_type
                        .as_ref()
                        .map(|s| self.parse_type_annotation_pure(s, ns_str, alias_map))
                        .unwrap_or(TypeExpr::Any);
                    TypeExpr::Function(params.into(), Arc::new(ret))
                } else {
                    TypeExpr::Any
                }
            }
            Value::Lambda(lambda) => {
                let params: Vec<TypeExpr> = lambda
                    .args
                    .args
                    .iter()
                    .map(|arg| {
                        arg.type_annotation
                            .as_ref()
                            .map(|s| self.parse_type_annotation_pure(s, ns_str, alias_map))
                            .unwrap_or(TypeExpr::Any)
                    })
                    .collect();
                TypeExpr::Function(params.into(), Arc::new(TypeExpr::Any))
            }
            Value::TypeDef(type_def) => {
                let short = type_def.name.name().to_string();
                let qualified = format!("{}/{}", ns_str, short);
                TypeExpr::Named(qualified)
            }
            Value::TypeImplementation(_) => {
                // Coercion functions: shape is (Source) -> Target. We don't
                // need to record a precise signature here because
                // `infer_function_call_type`'s `::hot::type/X` path handles
                // coercions via `impl_registry` directly.
                TypeExpr::Function([TypeExpr::Any].into(), Arc::new(TypeExpr::Any))
            }
            Value::Ref(Ref::Ns(ns_ref)) => {
                // var imports: `local-var ::ns/var` → look up the source.
                match self.lookup_qualified_ns_ref(ns_ref, alias_map) {
                    Some(resolved) if !matches!(resolved, TypeExpr::Any) => resolved,
                    // Unknown or still `Any`: the target may resolve once more
                    // of the program has been seen.
                    _ => {
                        self.pending_dependency.set(true);
                        TypeExpr::Any
                    }
                }
            }
            Value::Ref(Ref::Var(var_ref)) => {
                // Same-namespace top-level aliases (`alias original`) need to
                // preserve known record shapes when imported from another
                // namespace. `collect_qualified_variables` iterates to a fixed
                // point, so chained aliases converge as earlier entries become
                // known.
                if var_ref.var.deep_path.is_none() && var_ref.var.deep_set.is_none() {
                    let target_name = var_ref.var.sym.name();
                    if target_name != var.sym.name() {
                        let qualified = format!("{}/{}", ns_str, target_name);
                        return match self.qualified_variables.get(&qualified) {
                            Some(resolved) if !matches!(resolved, TypeExpr::Any) => {
                                resolved.clone()
                            }
                            _ => {
                                self.pending_dependency.set(true);
                                TypeExpr::Any
                            }
                        };
                    }
                }
                TypeExpr::Any
            }
            Value::MultipleValues(values) => {
                // Var imports declared as `local ::ns/var` are parsed into
                // [VarRef(local-self), Ref::Ns(target)]. Skip self-VarRefs and
                // pick the first informative entry.
                let arities: usize = values
                    .iter()
                    .map(|v| match v {
                        Value::Fn(defs) => defs.len(),
                        _ => 0,
                    })
                    .sum();
                if arities > 1 {
                    return self.parse_type_annotation_pure("Fn", ns_str, alias_map);
                }
                for v in values {
                    let inferred = self.shallow_infer_top_level_type(var, v, alias_map, ns_str);
                    if !matches!(inferred, TypeExpr::Any) {
                        return inferred;
                    }
                }
                TypeExpr::Any
            }
            Value::MapWithSpread { .. } => {
                TypeExpr::Map(Arc::new(TypeExpr::Any), Arc::new(TypeExpr::Any))
            }
            _ => TypeExpr::Any,
        };
        self.apply_annotation_constraint_pure(
            inferred,
            var.type_annotation.as_deref(),
            ns_str,
            alias_map,
        )
    }

    /// Resolve a `Ref::Ns` to a fully-qualified `::ns/var` key and look it up
    /// in `qualified_variables`. Honors the local alias map so writing
    /// `::a/api-url` after `::a ::test::parity::a` resolves to
    /// `::test::parity::a/api-url`.
    fn lookup_qualified_ns_ref(
        &self,
        ns_ref: &crate::lang::ast::NsRef,
        alias_map: &AHashMap<String, String>,
    ) -> Option<TypeExpr> {
        let qualified = Self::qualified_ns_ref_name(ns_ref, alias_map)?;
        self.qualified_variables.get(&qualified).cloned()
    }

    /// The qualified name (`::hot::ctx/get`) a `::alias/name` reference
    /// names, resolving its namespace through `alias_map`.
    fn qualified_ns_ref_name(
        ns_ref: &crate::lang::ast::NsRef,
        alias_map: &AHashMap<String, String>,
    ) -> Option<String> {
        let func_name = ns_ref.function_name.as_ref()?;
        let mut qualified = ns_ref.ns.to_string();
        if let Some(resolved) = alias_map.get(&qualified) {
            qualified.clone_from(resolved);
        }
        qualified.push('/');
        qualified.push_str(func_name);
        Some(qualified)
    }

    /// Record a top-level function's arities and declared return types,
    /// or the function a var import (`local ::ns/fn`) names, for
    /// `declared_call_return_type`.
    fn record_declared_function(
        &mut self,
        qualified: &str,
        value: &Value,
        alias_map: &AHashMap<String, String>,
        ns_str: &str,
    ) {
        let mut fn_defs = Vec::new();
        collect_fn_defs(value, &mut fn_defs);
        if fn_defs.is_empty() {
            if let Some(target) = Self::imported_function(value, alias_map) {
                self.declared_functions
                    .insert(qualified.to_string(), DeclaredFunction::Import(target));
            }
            return;
        }
        let new_arities = fn_defs.iter().map(|fn_def| DeclaredArity {
            params: fn_def.args.args.len(),
            variadic: fn_def.args.variadic,
            return_type: fn_def.return_type.clone(),
        });
        // The parser can split one function's arities across several
        // top-level entries, so add to what an earlier entry recorded.
        match self.declared_functions.get_mut(qualified) {
            Some(DeclaredFunction::Arities { arities, .. }) => arities.extend(new_arities),
            _ => {
                self.declared_functions.insert(
                    qualified.to_string(),
                    DeclaredFunction::Arities {
                        namespace: ns_str.to_string(),
                        arities: new_arities.collect(),
                    },
                );
            }
        }
    }

    /// The qualified function or type a var import (`local ::ns/fn`) names.
    fn imported_function(value: &Value, alias_map: &AHashMap<String, String>) -> Option<String> {
        match value {
            Value::Ref(Ref::Ns(ns_ref)) => Self::qualified_ns_ref_name(ns_ref, alias_map),
            // `local ::ns/fn` parses as `[VarRef(local), Ref::Ns(target)]`.
            Value::MultipleValues(values) => values
                .iter()
                .find_map(|v| Self::imported_function(v, alias_map)),
            _ => None,
        }
    }

    /// Pure (no `&mut self`) variant of `parse_type_annotation` for use in the
    /// pre-pass where we don't want to mutate the checker. Falls through to
    /// the regular parser; we only call it for declared annotations, which
    /// are the simple cases the parser already handles deterministically.
    ///
    /// The annotation is read as `namespace` reads it, through that
    /// namespace's `aliases`, own types and var imports. Read with no
    /// namespace, `::m/Config` kept its alias and `Config` found no type of
    /// its own, and the leftover name then stood for whichever `Config` the
    /// program declared last.
    fn parse_type_annotation_pure(
        &self,
        annotation: &str,
        namespace: &str,
        aliases: &AHashMap<String, String>,
    ) -> TypeExpr {
        // Most annotations are a built-in name, which needs no registry.
        if let Some(builtin) = self.try_resolve_builtin_type(annotation.trim()) {
            return builtin;
        }

        // The mutating path is only "mutating" because it might emit errors;
        // for the pre-pass we discard those by routing through a scratch
        // checker. Its answer depends only on the annotation, the namespace
        // it is read in and the registries copied here, so one scratch
        // serves every annotation until a registry changes. (Building a
        // checker and cloning the registries per annotation made the
        // pre-pass cost annotations x types: most of the type check on a
        // large project.)
        let mut slot = self.annotation_scratch.borrow_mut();
        if slot
            .as_ref()
            .is_none_or(|scratch| scratch.generation != self.registry_generation)
        {
            let mut checker = Box::new(TypeChecker::new());
            checker.qualified_types = self.qualified_types.clone();
            checker.custom_constructors = self.custom_constructors.clone();
            checker.core_types = self.core_types.clone();
            checker.type_imports = self.type_imports.clone();
            checker.held_namespaces = self.held_namespaces.clone();
            checker.declared_names = self.declared_names.clone();
            // An `Enum.Variant` annotation reads its enum's declaration.
            checker.context.types = self.context.types.clone();
            checker.import_targets = self.import_targets.clone();
            *slot = Some(AnnotationScratch {
                generation: self.registry_generation,
                checker,
                namespace: None,
                parsed: AHashMap::new(),
            });
        }
        let scratch = slot.as_mut().expect("scratch was just ensured");
        if let Some(parsed) = scratch
            .parsed
            .get(namespace)
            .and_then(|parsed| parsed.get(annotation))
        {
            return parsed.clone();
        }
        if scratch.namespace.as_deref() != Some(namespace) {
            scratch.checker.context.current_namespace = namespace.to_string();
            scratch.checker.context.set_current_aliases(aliases.clone());
            scratch.namespace = Some(namespace.to_string());
        }
        let parsed = scratch.checker.parse_type_annotation(annotation, None);
        // Only the type is wanted; drop whatever the parse reported.
        scratch.checker.errors = CompilerErrors::new();
        scratch
            .parsed
            .entry(namespace.to_string())
            .or_default()
            .insert(annotation.to_string(), parsed.clone());
        parsed
    }

    /// Register a top-level `(var, value)` pair, picking up `TypeDef`s,
    /// `TypeImplementation`s, and `core: true` metadata. Mirrors the original
    /// inline match so the per-namespace loop can stay readable.
    fn register_top_level_value(
        &mut self,
        ns_str: &str,
        var: &crate::lang::ast::Var,
        value: &Value,
    ) {
        match value {
            Value::TypeDef(type_def) => {
                let short = var.sym.name().to_string();
                let qualified =
                    self.register_type_declaration(ns_str, &short, type_def, var.src.as_ref());

                if CoreVariableRegistry::has_core_metadata(var) {
                    self.registry_generation += 1;
                    self.core_types.insert(short, qualified);
                }

                if let Some(impls) = &type_def.implementations {
                    for ti in impls {
                        self.register_implementation(
                            &ti.source_type,
                            &ti.target_type,
                            ti.src.as_ref(),
                            ns_str,
                            true,
                        );
                    }
                }
            }
            Value::TypeImplementation(ti) => {
                self.register_implementation(
                    &ti.source_type,
                    &ti.target_type,
                    ti.src.as_ref(),
                    ns_str,
                    true,
                );
            }
            _ => {}
        }
    }

    /// Register the type `short` that `type_def` declares in `ns_str`, at
    /// the top of the namespace or in a body, under its qualified name:
    /// what the name resolves to, its metadata and its constructors.
    /// Returns the qualified name.
    fn register_type_declaration(
        &mut self,
        ns_str: &str,
        short: &str,
        type_def: &crate::lang::ast::TypeDef,
        src: Option<&Source>,
    ) -> String {
        let qualified = format!("{}/{}", ns_str, short);

        // Pre-register enum/literal-union metadata first so the
        // resolver below can read back the *accumulated* literal
        // members for open literal unions (a second declaration
        // contributes additional members and must update the
        // resolved expression to reflect the union).
        self.register_enum_metadata(short, ns_str, type_def, src);

        // A declaration of constructors only (`Lbl type fn (n: Int)`)
        // adds to the type another declaration gives (`Lbl type Str`),
        // which keeps its shape.
        let constructors_only = type_def.fields.is_none()
            && type_def.type_alias.is_none()
            && type_def.variants.is_none()
            && type_def.refinement.is_none();
        let declared_elsewhere = constructors_only
            && (self.alias_bases.contains_key(&qualified)
                || self.qualified_types.contains_key(&qualified));
        if !declared_elsewhere {
            self.alias_bases.remove(&qualified);
        }
        let resolved = if declared_elsewhere {
            None
        } else if ns_str == "::hot::type"
            && let Some(primitive) = self.try_resolve_builtin_type(short)
        {
            Some(primitive)
        } else if let Some(td) = self.context.types.get(&qualified)
            && td.is_literal_union
        {
            // Build the resolved type from the *accumulated*
            // literal members so re-declarations of an open
            // literal union update the union's shape. For closed
            // literal unions this is identical to the original
            // alias (one declaration, no accumulation). The
            // qualified entry, not the short-name one, which also
            // holds same-named types from other namespaces.
            Some(Self::literal_members_to_type_expr(&td.literal_members))
        } else if let Some(alias) = &type_def.type_alias {
            // Mixed/non-literal aliases (e.g. `Foo type Int | Str`)
            // fall through here.
            self.alias_bases.insert(
                qualified.clone(),
                AliasBase {
                    namespace: ns_str.to_string(),
                    base: alias.clone(),
                    refined: type_def.refinement.is_some(),
                },
            );
            Some(Self::ast_type_to_type_expr(alias))
        } else {
            Some(TypeExpr::Named(qualified.clone()))
        };

        if let Some(resolved) = resolved {
            self.registry_generation += 1;
            self.qualified_types.insert(qualified.clone(), resolved);
        }
        if let Some(constructors) = &type_def.constructor_functions {
            self.registry_generation += 1;
            self.custom_constructors.insert(qualified.clone());
            let defs = self
                .custom_constructor_defs
                .entry(qualified.clone())
                .or_default();
            for constructor in constructors {
                if !defs.contains(constructor) {
                    defs.push(constructor.clone());
                }
            }
        }
        qualified
    }

    /// Enforce exhaustiveness/default-arm rules for a `match` flow.
    ///
    /// - `enum open` subjects must include a `_` default arm. The variant
    ///   set is unbounded (any package may enroll new variants via
    ///   `Source -> Enum.X` arrows), so the type checker can't prove the
    ///   match handles every future case.
    /// - Closed `enum` subjects must either name every declared variant
    ///   or include a `_` default arm.
    /// - Closed literal-union subjects (`Severity`, `Severity?`, an inline
    ///   `"a" | "b"`) must cover every member, `null` included for a
    ///   nullable subject, or include a default arm. Open literal unions
    ///   aren't checked.
    /// - Arms naming `Result` match the subject as a Result. A `Result` or
    ///   `Result.Ok` arm takes every `Ok`, so nothing is left to cover; a
    ///   `Result.Err` arm covers no value, and the other arms still must.
    ///
    /// A standalone `match` on a call takes the callee's declared return
    /// type (`declared_call_return_type`). When the subject type can't be
    /// tied to a declared enum or literal union (matches on `Int`/`Str`
    /// literals, on `Any`, on a call whose callee declares no return
    /// type), no error is emitted.
    fn check_match_exhaustiveness(&mut self, flow: &Flow) {
        let Some(subject_type) = self.match_subject_stack.last().and_then(|s| s.ty.clone()) else {
            return;
        };
        let arms: Vec<&MatchArm> = Self::flow_arms(flow).collect();
        // A `fn match` body has no source of its own: point at the
        // function, or failing that its first arm.
        let location = flow
            .src
            .clone()
            .or_else(|| self.current_def_src.clone())
            .or_else(|| arms.first().and_then(|arm| arm.src.clone()))
            .map(|src| self.source_to_error_location(&src));
        self.warn_err_skips_default(&subject_type, &arms);
        let subject_type = self.consumed_subject(&subject_type, &arms);
        self.check_match_exhaustiveness_for(&subject_type, &arms, location);
        self.warn_dead_arms(&arms);
        self.warn_impossible_arms(&subject_type, &arms);
    }

    /// The type a `match` compares its arms to. A subject that is a `Result`
    /// gives them what its Ok holds: with no arm that names `Result` the
    /// match consumes it, as a parameter does, and a `Result.Err` arm next to
    /// others takes only the Err. A `Result` or `Result.Ok` arm takes the
    /// `Result` as it is.
    fn consumed_subject(&self, subject: &TypeExpr, arms: &[&MatchArm]) -> TypeExpr {
        let takes_ok = arms.iter().any(|arm| {
            Self::arm_atoms(arm).any(|(name, variant, _)| self.atom_takes_every_ok(name, variant))
        });
        let only_results = arms.iter().all(|arm| {
            !Self::is_default_arm(arm)
                && Self::arm_atoms(arm)
                    .all(|(name, variant, _)| self.atom_names_result(name, variant))
        });
        if takes_ok || only_results {
            return subject.clone();
        }
        Self::ok_type(subject)
    }

    /// What a value declared `ty` is once consumed: `T` for `Result<T, E>`,
    /// within a union or a nullable type too, and `Any` for a bare `Result`.
    fn ok_type(ty: &TypeExpr) -> TypeExpr {
        match ty {
            TypeExpr::Generic(_, params) if Self::names_result(ty) => {
                params.first().cloned().unwrap_or(TypeExpr::Any)
            }
            _ if Self::names_result(ty) => TypeExpr::Any,
            TypeExpr::Optional(inner) => match Self::ok_type(inner) {
                TypeExpr::Any => TypeExpr::Any,
                held => TypeExpr::Optional(Arc::new(held)),
            },
            TypeExpr::Union(members) if members.iter().any(Self::may_be_result) => {
                let held: Vec<TypeExpr> = members.iter().map(Self::ok_type).collect();
                if held.contains(&TypeExpr::Any) {
                    TypeExpr::Any
                } else {
                    Self::union_of_arms(held)
                }
            }
            other => other.clone(),
        }
    }

    /// Whether `ty` is `Result`, or a union or nullable type with it.
    fn may_be_result(ty: &TypeExpr) -> bool {
        match ty {
            TypeExpr::Optional(inner) => Self::may_be_result(inner),
            TypeExpr::Union(members) => members.iter().any(Self::may_be_result),
            _ => Self::names_result(ty),
        }
    }

    /// `unhandled-err` warning: a default or `Any` arm of a `match` whose
    /// subject is declared a `Result` and that has no arm naming `Result`.
    /// The match consumes its subject, so an Err halts before any arm runs.
    fn warn_err_skips_default(&mut self, subject: &TypeExpr, arms: &[&MatchArm]) {
        if !Self::may_be_result(subject)
            || arms.iter().any(|arm| {
                Self::arm_atoms(arm).any(|(name, variant, _)| self.atom_names_result(name, variant))
            })
        {
            return;
        }
        let Some(arm) = arms.iter().find(|arm| Self::takes_any_value(arm)) else {
            return;
        };
        let location = arm.src.as_ref().map(|s| self.source_to_error_location(s));
        if self.warned_at("unhandled-err", &location) {
            return;
        }
        self.errors.add_warning(CompilerError::Constraint {
            code: "unhandled-err",
            message: "the matched value may be an `Err`, which this arm doesn't take: with no arm \
                      that names `Result`, an `Err` halts before any arm runs"
                .to_string(),
            help: Some("add a `Result.Err` arm to handle the error".to_string()),
            warning: true,
            location,
        });
    }

    /// Whether `arm` takes every value: a default arm, or one with `Any`.
    fn takes_any_value(arm: &MatchArm) -> bool {
        Self::is_default_arm(arm)
            || Self::arm_atoms(arm).any(|(name, variant, literal)| {
                variant.is_none()
                    && literal.is_none()
                    && name
                        .as_deref()
                        .is_some_and(|name| Self::short_type_name(name) == "Any")
            })
    }

    /// `arm-never-matches` warning for an arm whose every pattern an earlier
    /// arm takes: a repeated type, variant or value, a value after its type
    /// (`Int => .. 5 => ..`), and any arm after `_`.
    fn warn_dead_arms(&mut self, arms: &[&MatchArm]) {
        let namespace = self.context.current_namespace.clone();
        let mut taken: Vec<(String, Option<String>)> = Vec::new();
        let mut taken_values: Vec<Val> = Vec::new();
        let (mut takes_ok, mut takes_err) = (false, false);
        for arm in arms {
            let everything = takes_ok && takes_err;
            let mut atoms = Vec::new();
            for (name, variant, literal) in Self::arm_atoms(arm) {
                let key = name.as_deref().map_or_else(String::new, |name| {
                    self.parse_type_annotation_in(name, &namespace).to_string()
                });
                let is_result = self.atom_names_result(name, variant);
                atoms.push((key, variant.clone(), literal.as_deref(), is_result));
            }
            let covered = |(key, variant, literal, is_result): &(
                String,
                Option<String>,
                Option<&Value>,
                bool,
            )| {
                if takes_ok && !is_result {
                    return true;
                }
                match literal {
                    Some(Value::Val(value, _)) => {
                        let base = match value {
                            Val::Int(_) => "Int",
                            Val::Dec(_) => "Dec",
                            Val::Str(_) => "Str",
                            Val::Bool(_) => "Bool",
                            Val::Null => "Null",
                            _ => return false,
                        };
                        taken
                            .iter()
                            .any(|(key, variant)| variant.is_none() && key == base)
                            || taken_values.iter().any(|seen| {
                                std::mem::discriminant(seen) == std::mem::discriminant(value)
                                    && seen == value
                            })
                    }
                    Some(_) => false,
                    None => taken.iter().any(|(seen, seen_variant)| {
                        seen == key && (seen_variant.is_none() || seen_variant == variant)
                    }),
                }
            };
            let dead = everything || (!Self::is_default_arm(arm) && atoms.iter().all(covered));
            if dead {
                self.warn_dead_arm(arm);
                continue;
            }
            if Self::takes_any_value(arm) {
                (takes_ok, takes_err) = (true, true);
                continue;
            }
            for (key, variant, literal, is_result) in atoms {
                if is_result {
                    takes_ok |= variant.as_deref() != Some("Err");
                    takes_err |= variant.as_deref() != Some("Ok");
                }
                match literal {
                    Some(Value::Val(value, _)) => taken_values.push(value.clone()),
                    Some(_) => {}
                    None => taken.push((key, variant)),
                }
            }
        }
    }

    fn warn_dead_arm(&mut self, arm: &MatchArm) {
        let location = arm.src.as_ref().map(|s| self.source_to_error_location(s));
        if self.warned_at("arm-never-matches", &location) {
            return;
        }
        self.errors.add_warning(CompilerError::Constraint {
            code: "arm-never-matches",
            message: "an earlier arm takes every value this one does, so this arm never matches"
                .to_string(),
            help: Some("remove this arm, or move it above the earlier one".to_string()),
            warning: true,
            location,
        });
    }

    /// `arm-never-matches` warning for an arm of a built-in type, or a value
    /// of one, on a subject declared as other built-in types: `Str =>` on an
    /// `Int`. Numbers are one kind here, since they convert to each other,
    /// and an arm for null is left alone.
    fn warn_impossible_arms(&mut self, subject: &TypeExpr, arms: &[&MatchArm]) {
        fn kind(ty: &TypeExpr) -> Option<&'static str> {
            Some(match ty {
                TypeExpr::Int
                | TypeExpr::Dec
                | TypeExpr::Literal(LiteralType::Int(_) | LiteralType::Dec(_)) => "number",
                TypeExpr::Str | TypeExpr::Literal(LiteralType::Str(_)) => "Str",
                TypeExpr::Bool | TypeExpr::Literal(LiteralType::Bool(_)) => "Bool",
                TypeExpr::Bytes => "Bytes",
                TypeExpr::Vec(_) => "Vec",
                TypeExpr::Map(_, _) => "Map",
                TypeExpr::Null | TypeExpr::Literal(LiteralType::Null) => "null",
                _ => return None,
            })
        }
        let mut members = Vec::new();
        let held = match subject {
            TypeExpr::Optional(inner) => inner.as_ref(),
            other => other,
        };
        Self::flatten_union(held, &mut members);
        let Some(kinds) = members.iter().map(kind).collect::<Option<Vec<_>>>() else {
            return;
        };
        if kinds.iter().all(|kind| *kind == "null") {
            return;
        }
        let namespace = self.context.current_namespace.clone();
        for arm in arms {
            let mut never = None;
            for (name, variant, literal) in Self::arm_atoms(arm) {
                let arm_type = match (name, variant, literal.as_deref()) {
                    (_, _, Some(value)) => Self::compared_literal(value).map(TypeExpr::Literal),
                    (Some(name), None, None) => {
                        Some(self.parse_type_annotation_in(name, &namespace))
                    }
                    _ => None,
                };
                let impossible = arm_type
                    .as_ref()
                    .and_then(kind)
                    .is_some_and(|kind| kind != "null" && !kinds.contains(&kind));
                if !impossible {
                    never = None;
                    break;
                }
                never = arm_type.map(|ty| ty.to_string());
            }
            if let Some(shown) = never {
                self.warn_arm_never_matches(arm, &shown, &subject.to_string());
            }
        }
    }

    /// The function written as a branch of an `if` (or an argument of `and`
    /// or `or`) that `value` calls: `if(c, () { .. })` gives the function and
    /// doesn't run it.
    fn function_branch<'v>(
        &self,
        value: &'v Value,
    ) -> Option<(&'static str, &'v crate::lang::ast::FnCallArg)> {
        let call = match value {
            Value::FnCall(call) => call,
            Value::Flow(flow) if flow.flow_type == FlowType::Pipe => {
                match flow.expressions.last() {
                    Some(Value::FnCall(call)) => call,
                    _ => return None,
                }
            }
            _ => return None,
        };
        if call.result_path.is_some() {
            return None;
        }
        let name = self
            .condition_test(call)
            .filter(|name| matches!(*name, "if" | "and" | "or"))?;
        call.args.iter().find_map(|arg| match &arg.value {
            Value::Lambda(lambda) if lambda.args.args.is_empty() => Some((name, arg)),
            nested => self.function_branch(nested),
        })
    }

    /// `function-never-called` warning: a function written as a branch of
    /// `if` where nothing can call it, because the statement's value is
    /// dropped or its declared type (`wanted`) is no function.
    fn warn_function_never_called(&mut self, value: &Value, wanted: Option<(&str, &str)>) {
        let Some((name, arg)) = self.function_branch(value) else {
            return;
        };
        let location = arg
            .src
            .as_ref()
            .or(self.current_def_src.as_ref())
            .map(|s| self.source_to_error_location(s));
        if self.warned_at("function-never-called", &location) {
            return;
        }
        let why = match wanted {
            Some((declared, ty)) => format!("`{declared}` is declared `{ty}`"),
            None => "nothing uses the result".to_string(),
        };
        self.errors.add_warning(CompilerError::Constraint {
            code: "function-never-called",
            message: format!(
                "`{name}` gives this function without calling it, and {why}, so it never runs"
            ),
            help: Some(
                "write the code as a block, `{ .. }`, which runs when its branch is taken"
                    .to_string(),
            ),
            warning: true,
            location,
        });
    }

    /// The value a function body or a block gives: its last expression.
    fn last_expression(value: &Value) -> &Value {
        match value {
            Value::Flow(flow)
                if flow.flow_type == FlowType::Serial && flow.result_modifier.is_none() =>
            {
                flow.expressions.last().map_or(value, Self::last_expression)
            }
            other => other,
        }
    }

    /// The arms of a `match` flow (a `fn match` body).
    fn flow_arms(flow: &Flow) -> impl Iterator<Item = &MatchArm> {
        flow.expressions.iter().filter_map(|e| match e {
            Value::MatchArm(arm) => Some(&**arm),
            _ => None,
        })
    }

    /// The enum declaration a type name written in the current namespace
    /// names (`Dir`, `::alias/Dir`, a var import, a core type or a type a
    /// body declares), with its qualified name. `None` for a local binding
    /// and anything that isn't an enum.
    fn enum_declaration(&self, type_name: &str) -> Option<(String, &TypeDefinition)> {
        let resolved = if type_name.starts_with("::") {
            self.try_resolve_namespaced_type(type_name)?
        } else {
            if !type_name.starts_with(char::is_uppercase)
                || self.context.is_shadowing_local(type_name)
            {
                return None;
            }
            self.try_resolve_local_type(type_name)
                .or_else(|| self.try_resolve_core_type(type_name))?
        };
        let TypeExpr::Named(qualified) = resolved else {
            return None;
        };
        let declaration = self.context.types.get(&qualified)?;
        (qualified.contains('/') && declaration.is_enum).then_some((qualified, declaration))
    }

    /// The enum and variant a `Type.Variant` reference (`Dir.Up`,
    /// `::alias/Dir.Up`) names, as written.
    fn variant_reference_parts(&self, value: &Value) -> Option<(String, String, Option<Source>)> {
        use crate::lang::ast::DeepPath;
        match value {
            Value::Ref(Ref::Var(var_ref)) => {
                let variant = match var_ref.var.deep_path.as_ref()? {
                    DeepPath::Key(key) => key,
                    DeepPath::Chain(head, _) => match &**head {
                        DeepPath::Key(key) => key,
                        _ => return None,
                    },
                    _ => return None,
                };
                let src = var_ref.src.clone().or_else(|| var_ref.var.src.clone());
                Some((var_ref.var.sym.name().to_string(), variant.clone(), src))
            }
            Value::Ref(Ref::Ns(ns_ref)) => {
                // The member a variant reference names is `Type.Variant`.
                if !ns_ref.function_name.as_ref()?.contains('.') {
                    return None;
                }
                let qualified =
                    Self::qualified_ns_ref_name(ns_ref, self.context.current_aliases_ref())?;
                let (namespace, member) = qualified.rsplit_once('/')?;
                let (type_name, variant) = member.split_once('.')?;
                Some((
                    format!("{namespace}/{type_name}"),
                    variant.to_string(),
                    ns_ref.src.clone(),
                ))
            }
            _ => None,
        }
    }

    /// `unknown-variant` warning: `Type.Variant` naming a variant its enum
    /// doesn't declare, such as a misspelled `Dir.Upp`. Evaluating it fails
    /// at run time, but 3.0.0 accepted it, and a program that never
    /// evaluates it runs.
    fn check_variant_reference(&mut self, value: &Value) {
        let Some((type_name, variant, src)) = self.variant_reference_parts(value) else {
            return;
        };
        let Some((qualified, declaration)) = self.enum_declaration(&type_name) else {
            return;
        };
        if self.declares_variant(&qualified, declaration, &variant) {
            return;
        }
        let message = self.unknown_variant_message(&type_name, &variant, declaration);
        let location = src.map(|s| self.source_to_error_location(&s));
        self.warn_unknown_variant(message, location);
    }

    /// The type of a `Type.Variant` reference (`Dir.Up`, `::alias/Dir.Up`)
    /// naming a variant its enum has: the variant's own type,
    /// `::ns/Dir.Up`. `None` for anything else, and for `Result`'s
    /// variants, which stand for the value they hold.
    fn variant_value_type(&self, value: &Value) -> Option<TypeExpr> {
        let (type_name, variant, _) = self.variant_reference_parts(value)?;
        // `Result` values unwrap wherever they're used, a local `Result`
        // enum's too (see `names_result`).
        if self.atom_names_result(&Some(type_name.clone()), &None)
            || Self::short_type_name(&type_name) == "Result"
        {
            return None;
        }
        let (qualified, declaration) = self.enum_declaration(&type_name)?;
        self.declares_variant(&qualified, declaration, &variant)
            .then(|| TypeExpr::Named(format!("{qualified}.{variant}")))
    }

    /// Whether the enum declared as `qualified` has `variant`, declared or
    /// enrolled by an arrow.
    fn declares_variant(
        &self,
        _qualified: &str,
        declaration: &TypeDefinition,
        variant: &str,
    ) -> bool {
        // Arrows enroll their variant under the enum's qualified name (see
        // `register_implementation`), never under another namespace's
        // same-named enum.
        declaration.variants.contains(variant)
    }

    /// `unknown-variant` warning for a match arm naming a variant its enum
    /// doesn't declare (`Dir.Dwn =>`). The arm never matches, so the value
    /// falls through to a later arm.
    fn check_arm_variants<'a>(&mut self, arms: impl Iterator<Item = &'a MatchArm>) {
        for arm in arms {
            for (type_name, variant, _) in Self::arm_atoms(arm) {
                let (Some(type_name), Some(variant)) = (type_name, variant) else {
                    continue;
                };
                if self.atom_names_result(&Some(type_name.clone()), &Some(variant.clone())) {
                    continue;
                }
                let Some((qualified, declaration)) = self.enum_declaration(type_name) else {
                    continue;
                };
                if self.declares_variant(&qualified, declaration, variant) {
                    continue;
                }
                let message = format!(
                    "{}, so this arm never matches",
                    self.unknown_variant_message(type_name, variant, declaration)
                );
                let location = arm.src.as_ref().map(|s| self.source_to_error_location(s));
                self.warn_unknown_variant(message, location);
            }
        }
    }

    fn unknown_variant_message(
        &self,
        type_name: &str,
        variant: &str,
        declaration: &TypeDefinition,
    ) -> String {
        let mut known: Vec<&str> = declaration.variants.iter().map(String::as_str).collect();
        known.sort_unstable();
        let shown = Self::short_type_name(type_name);
        if known.is_empty() {
            format!("`{shown}` has no variant `{variant}`")
        } else {
            format!(
                "`{shown}` has no variant `{variant}` (its variants: {})",
                known.join(", ")
            )
        }
    }

    fn warn_unknown_variant(&mut self, message: String, location: Option<ErrorLocation>) {
        if self.errors.warnings.iter().any(|e| {
            matches!(e, CompilerError::Constraint { code: "unknown-variant", location: l, .. } if *l == location)
        }) {
            return;
        }
        self.errors.add_warning(CompilerError::Constraint {
            code: "unknown-variant",
            message,
            help: Some("check the spelling".to_string()),
            warning: true,
            location,
        });
    }

    /// Same exhaustiveness logic as `check_match_exhaustiveness` but driven
    /// by an explicit subject type and arm list. Used by standalone
    /// `Value::Match(MatchExpr)` (where the subject is part of the AST node
    /// rather than the implicit first parameter of a `fn match`) and by
    /// match-flow checking via `check_match_exhaustiveness`.
    fn check_match_exhaustiveness_for(
        &mut self,
        subject_type: &TypeExpr,
        arms: &[&MatchArm],
        location: Option<ErrorLocation>,
    ) {
        if arms.iter().any(|arm| {
            Self::arm_atoms(arm)
                .any(|(type_name, variant, _)| self.atom_takes_every_ok(type_name, variant))
        }) {
            self.warn_swallowed_err(arms, location);
            return;
        }

        if let Some(subject) = self.literal_union_subject(subject_type) {
            self.check_literal_union_exhaustiveness(subject, arms, location);
            return;
        }

        if let TypeExpr::Union(_) = subject_type {
            self.check_union_exhaustiveness(subject_type, arms, location);
            return;
        }
        // A nullable union (`Order?`) is the union with `Null` in it.
        if let TypeExpr::Optional(inner) = subject_type
            && let TypeExpr::Union(_) = inner.as_ref()
        {
            let mut members = Vec::new();
            Self::flatten_union(inner, &mut members);
            if !members.contains(&TypeExpr::Null) {
                members.push(TypeExpr::Null);
            }
            self.check_union_exhaustiveness(&TypeExpr::union_from(members), arms, location);
            return;
        }

        // A plain Map, annotated or not, carries no type tag, and the VM
        // matches a record type's arm only on a value its constructor built.
        if let TypeExpr::Record { nominal: false, .. } = subject_type {
            for arm in arms {
                for (type_name, variant, value_literal) in Self::arm_atoms(arm) {
                    if let (Some(type_name), None, None) = (type_name, variant, value_literal)
                        && self.declared_outside_hot_std(type_name)
                        && self
                            .named_type_definition(type_name)
                            .is_some_and(|td| td.is_struct)
                    {
                        self.warn_arm_never_matches(arm, type_name, "Map");
                    }
                }
            }
            return;
        }

        let Some(subject_name) = Self::type_expr_name(subject_type).map(str::to_string) else {
            return;
        };

        // A variant subject (`Action.AddItem`) holds that one variant, and
        // a nullable one (`Action.AddItem?`) null too.
        if let Some((enum_fqn, variant)) = self.variant_type_parts(&subject_name) {
            let mut covered = false;
            let mut covers_null = !Self::type_admits_null(subject_type);
            for arm in arms {
                if Self::is_default_arm(arm) {
                    covered = true;
                    covers_null = true;
                    continue;
                }
                for (type_name, arm_variant, value_literal) in Self::arm_atoms(arm) {
                    if matches!(value_literal.as_deref(), Some(Value::Val(Val::Null, _)))
                        || (arm_variant.is_none()
                            && type_name.as_deref().is_some_and(|name| {
                                matches!(Self::short_type_name(name).as_str(), "Null" | "Any")
                            }))
                    {
                        covers_null = true;
                    }
                    if value_literal.is_some() || self.atom_names_result(type_name, arm_variant) {
                        continue;
                    }
                    let Some(type_name) = type_name else {
                        continue;
                    };
                    match arm_variant {
                        // A sibling variant's arm is left alone: the subject
                        // is often a binding the code goes on to vary.
                        // Another enum's variant never matches.
                        Some(arm_variant) => match self.enum_fqn(type_name) {
                            Some(arm_enum) if arm_enum == enum_fqn => {
                                covered |= *arm_variant == variant;
                            }
                            Some(_) => self.warn_arm_never_matches(
                                arm,
                                &format!("{type_name}.{arm_variant}"),
                                &subject_name,
                            ),
                            None => {}
                        },
                        None if Self::short_type_name(type_name) == "Any" => covered = true,
                        None => match self.arm_type_covers(type_name, &subject_name) {
                            Some(true) => covered = true,
                            Some(false) => {
                                self.warn_arm_never_matches(arm, type_name, &subject_name)
                            }
                            None => {}
                        },
                    }
                }
            }
            let mut missing = Vec::new();
            if !covered {
                missing.push(variant);
            }
            if !covers_null {
                missing.push("null".to_string());
            }
            if !missing.is_empty() {
                self.errors.add(CompilerError::NonExhaustiveMatch {
                    enum_name: Self::short_type_name(&enum_fqn),
                    missing_variants: missing,
                    subject: MatchSubject::Enum,
                    location,
                });
            }
            return;
        }

        // The subject's own declaration, by its qualified name: another
        // namespace's enum of the same short name is a different type.
        let Some(declared) = self.named_type_definition(&subject_name) else {
            return;
        };
        if !declared.is_enum {
            return;
        }
        let is_open = declared.enum_is_open;
        let declared_variants = declared.variants.clone();
        let subject_fqn = self
            .declared_type_fqn(&subject_name)
            .unwrap_or_else(|| subject_name.clone());
        let short_name = Self::short_type_name(&subject_fqn);

        let mut has_default = false;
        let mut has_type_level_cover = false;
        // A nullable subject (`Dir?`) needs an arm for `null` too.
        let nullable = Self::type_admits_null(subject_type);
        let mut covers_null = false;
        let mut covered: AHashSet<String> = AHashSet::new();
        let subject_is_result = Self::type_expr_name(subject_type)
            .is_some_and(|name| name == "::hot::type/Result" || name == "Result")
            && self.atom_names_result(&Some("Result".to_string()), &None);
        for arm in arms {
            if Self::is_default_arm(arm) {
                has_default = true;
                continue;
            }
            // Each atom of a union arm (`A | B =>`) contributes coverage
            // independently.
            for (type_name, variant, value_literal) in Self::arm_atoms(arm) {
                if self.atom_names_result(type_name, variant) {
                    // A `Result.Err` arm handles a `Result` subject's errors.
                    if variant.as_deref() == Some("Err") && subject_is_result {
                        covered.insert("Err".to_string());
                    }
                    continue;
                }
                if matches!(value_literal.as_deref(), Some(Value::Val(Val::Null, _)))
                    || (variant.is_none()
                        && type_name
                            .as_deref()
                            .is_some_and(|name| Self::short_type_name(name) == "Null"))
                {
                    covers_null = true;
                    continue;
                }
                if value_literal.is_some() {
                    continue;
                }
                let Some(type_name) = type_name else {
                    continue;
                };
                match variant {
                    // `Dir.Up` covers `Up` only when `Dir` is the subject's
                    // enum: `Way.Up`, or another namespace's `Dir.Up`, is a
                    // different value and never matches.
                    Some(variant) => match self.enum_fqn(type_name) {
                        Some(arm_enum) if arm_enum == subject_fqn => {
                            covered.insert(variant.clone());
                        }
                        Some(_) => self.warn_arm_never_matches(
                            arm,
                            &format!("{type_name}.{variant}"),
                            &subject_fqn,
                        ),
                        // An enum name the namespace can't resolve fails to
                        // compile on its own; count it by short name rather
                        // than pile a coverage error on top.
                        None if Self::short_type_name(type_name) == short_name => {
                            covered.insert(variant.clone());
                        }
                        None => {}
                    },
                    None => {
                        if Self::short_type_name(type_name) == "Any" {
                            // `Any` matches every value — as good as a default
                            // arm for both open and closed enums.
                            has_default = true;
                            continue;
                        }
                        match self.arm_type_covers(type_name, &subject_fqn) {
                            Some(true) => has_type_level_cover = true,
                            Some(false) => {
                                self.warn_arm_never_matches(arm, type_name, &subject_fqn)
                            }
                            None => {}
                        }
                    }
                }
            }
        }

        if has_default {
            return;
        }
        let null_missing = nullable && !covers_null;
        if is_open {
            // A type arm naming the enum (`Animal =>`) takes every variant,
            // enrolled ones included.
            if !has_type_level_cover {
                self.errors.add(CompilerError::OpenEnumMatchMissingDefault {
                    enum_name: short_name,
                    location,
                });
                return;
            }
        }

        let mut missing: Vec<String> = if has_type_level_cover {
            Vec::new()
        } else {
            declared_variants
                .iter()
                .filter(|v| !covered.contains(*v))
                .cloned()
                .collect()
        };
        if null_missing {
            missing.push("null".to_string());
        }
        if !missing.is_empty() {
            let mut sorted = missing;
            sorted.sort();
            self.errors.add(CompilerError::NonExhaustiveMatch {
                enum_name: short_name,
                missing_variants: sorted,
                subject: MatchSubject::Enum,
                location,
            });
        }
    }

    /// Whether `arm` is a default arm (`_ =>` or a bare `=>`).
    fn is_default_arm(arm: &MatchArm) -> bool {
        arm.type_name.is_none()
            && arm.variant.is_none()
            && arm.value_literal.is_none()
            && arm.alternatives.is_empty()
    }

    /// Whether a type arm naming `type_name` matches every value of the
    /// declared type `subject` (`Some(true)`), or none (`Some(false)`: it
    /// names another struct, enum or variant, such as a variant's payload
    /// type). `None` when that can't be told, such as for a built-in name.
    fn arm_type_covers(&mut self, type_name: &str, subject: &str) -> Option<bool> {
        let namespace = self.context.current_namespace.clone();
        let arm_type = self.parse_type_annotation_in(type_name, &namespace);
        let mut members = Vec::new();
        Self::flatten_union(&arm_type, &mut members);
        let mut declared_only = true;
        for member in &members {
            match Self::type_expr_name(member) {
                Some(name) if self.type_names_match(name, subject) => return Some(true),
                Some(name)
                    if self.variant_type_parts(name).is_some()
                        || self
                            .named_type_definition(name)
                            .is_some_and(|td| td.is_struct || td.is_enum) => {}
                _ => declared_only = false,
            }
        }
        (declared_only && !members.is_empty()).then_some(false)
    }

    /// `arm-never-matches` warning: a type or variant arm naming a type the
    /// subject's values never have, such as `Circle =>` on a `Shape` whose
    /// `Shape.Circle` variant holds a `Circle`. The VM matches the value's
    /// own type, so the value falls through to a later arm.
    fn warn_arm_never_matches(&mut self, arm: &MatchArm, type_name: &str, subject: &str) {
        let location = arm.src.as_ref().map(|s| self.source_to_error_location(s));
        if self.warned_at("arm-never-matches", &location) {
            return;
        }
        let shown = Self::short_type_name(type_name);
        self.errors.add_warning(CompilerError::Constraint {
            code: "arm-never-matches",
            message: format!(
                "the matched value is a `{}`, never a `{shown}`, so this arm never matches",
                Self::short_type_name(subject)
            ),
            help: Some(
                "match the subject's own type or variants; bind a variant's payload with `Enum.Variant (payload) =>`"
                    .to_string(),
            ),
            warning: true,
            location,
        });
    }

    /// `arm-never-matches` for an arm of literals that a closed literal
    /// union doesn't have, such as a misspelled `"actve" =>` on a
    /// `Status type "active" | "done"`.
    fn warn_literal_arm_never_matches(
        &mut self,
        arm: &MatchArm,
        literals: &[String],
        subject: &LiteralUnionSubject,
    ) {
        let location = arm.src.as_ref().map(|s| self.source_to_error_location(s));
        if self.warned_at("arm-never-matches", &location) {
            return;
        }
        self.errors.add_warning(CompilerError::Constraint {
            code: "arm-never-matches",
            message: format!(
                "{} isn't one of the values of `{}`, so this arm never matches",
                literals.join(" | "),
                subject.name
            ),
            help: Some("check the spelling".to_string()),
            warning: true,
            location,
        });
    }

    /// `t`'s members, with nested unions flattened.
    fn flatten_union(t: &TypeExpr, members: &mut Vec<TypeExpr>) {
        match t {
            TypeExpr::Union(parts) => {
                for part in parts.iter() {
                    Self::flatten_union(part, members);
                }
            }
            other => {
                if !members.contains(other) {
                    members.push(other.clone());
                }
            }
        }
    }

    /// The union of a flow's arm types. An arm that is itself a flow has a
    /// union of its own, so the members are flattened: a consumer that reads
    /// the members (`warn_annotation_mismatch`) would otherwise meet a union
    /// where it expects one alternative.
    fn union_of_arms(types: Vec<TypeExpr>) -> TypeExpr {
        let mut members = Vec::new();
        for t in &types {
            Self::flatten_union(t, &mut members);
        }
        match members.len() {
            1 => members.remove(0),
            _ => TypeExpr::union_from(members),
        }
    }

    /// Exhaustiveness for a `match` on a union whose members are records,
    /// enums or variants, as a named union of records is
    /// (`Order type Draft | Paid | Shipped`). Such a union is structural: a
    /// value of `Draft` is a member of `Order`. Every member needs an arm
    /// that takes it, or a default arm. Unions with a member this can't
    /// tell arms for (`Any`, a generic, an unresolved name) are left alone,
    /// and so are unions of built-in types only.
    fn check_union_exhaustiveness(
        &mut self,
        subject_type: &TypeExpr,
        arms: &[&MatchArm],
        location: Option<ErrorLocation>,
    ) {
        let Some(members) = self.checked_union_members(subject_type) else {
            return;
        };
        let namespace = self.context.current_namespace.clone();
        let mut covered = vec![false; members.len()];
        // Variants each enum member's variant arms cover.
        let mut variants_seen: Vec<AHashSet<String>> = vec![AHashSet::new(); members.len()];
        for arm in arms {
            if Self::is_default_arm(arm) {
                return;
            }
            for (type_name, variant, value_literal) in Self::arm_atoms(arm) {
                if let Some(literal) = value_literal {
                    let Value::Val(val, _) = literal.as_ref() else {
                        continue;
                    };
                    for (member, covered) in members.iter().zip(&mut covered) {
                        *covered |= match member {
                            TypeExpr::Literal(lit) => Self::literal_equals_val(lit, val),
                            TypeExpr::Null => matches!(val, Val::Null),
                            _ => false,
                        };
                    }
                    continue;
                }
                let Some(type_name) = type_name else {
                    continue;
                };
                if let Some(variant) = variant {
                    let Some(arm_enum) = self.enum_fqn(type_name) else {
                        continue;
                    };
                    for (i, member) in members.iter().enumerate() {
                        let Some(name) = Self::type_expr_name(member) else {
                            continue;
                        };
                        if let Some((enum_fqn, member_variant)) = self.variant_type_parts(name) {
                            covered[i] |= enum_fqn == arm_enum && member_variant == *variant;
                        } else if self.declared_type_fqn(name).as_deref() == Some(arm_enum.as_str())
                        {
                            variants_seen[i].insert(variant.clone());
                        }
                    }
                    continue;
                }
                if Self::short_type_name(type_name) == "Any" {
                    return;
                }
                let arm_type = self.parse_type_annotation_in(type_name, &namespace);
                let mut arm_members = Vec::new();
                Self::flatten_union(&arm_type, &mut arm_members);
                for (member, covered) in members.iter().zip(&mut covered) {
                    *covered |= arm_members
                        .iter()
                        .any(|arm_member| self.type_arm_member_takes(arm_member, member));
                }
            }
        }
        // An enum member is covered once its variant arms name every variant
        // of a closed enum.
        for (i, member) in members.iter().enumerate() {
            if covered[i] || variants_seen[i].is_empty() {
                continue;
            }
            if let Some(name) = Self::type_expr_name(member)
                && let Some(td) = self.named_type_definition(name)
                && td.is_enum
                && !td.enum_is_open
                && td.variants.iter().all(|v| variants_seen[i].contains(v))
            {
                covered[i] = true;
            }
        }
        let missing: Vec<String> = members
            .iter()
            .zip(&covered)
            .filter(|(_, covered)| !**covered)
            .map(|(member, _)| match Self::type_expr_name(member) {
                Some(name) => Self::short_type_name(name),
                None => member.to_string(),
            })
            .collect();
        if !missing.is_empty() {
            let shown: Vec<String> = members
                .iter()
                .map(|member| match Self::type_expr_name(member) {
                    Some(name) => Self::short_type_name(name),
                    None => member.to_string(),
                })
                .collect();
            self.errors.add(CompilerError::NonExhaustiveMatch {
                enum_name: shown.join(" | "),
                missing_variants: missing,
                subject: MatchSubject::TypeUnion,
                location,
            });
        }
    }

    /// The members of a union subject that `check_union_exhaustiveness`
    /// checks: one with a record, enum or variant member and no member it
    /// can't tell arms for (`Any`, a generic, an unresolved name).
    fn checked_union_members(&self, subject_type: &TypeExpr) -> Option<Vec<TypeExpr>> {
        if !matches!(subject_type, TypeExpr::Union(_)) {
            return None;
        }
        let mut members = Vec::new();
        Self::flatten_union(subject_type, &mut members);
        let mut declared = false;
        for member in &members {
            match member {
                TypeExpr::Int
                | TypeExpr::Dec
                | TypeExpr::Str
                | TypeExpr::Bool
                | TypeExpr::Bytes
                | TypeExpr::Null
                | TypeExpr::Literal(_)
                | TypeExpr::Vec(_)
                | TypeExpr::Map(_, _) => {}
                _ => match Self::type_expr_name(member) {
                    Some(name)
                        if !matches!(member, TypeExpr::Optional(_))
                            && (self.variant_type_parts(name).is_some()
                                || self
                                    .named_type_definition(name)
                                    .is_some_and(|td| td.is_struct || td.is_enum)) =>
                    {
                        declared = true;
                    }
                    _ => return None,
                },
            }
        }
        declared.then_some(members)
    }

    /// Whether `subject_type` is a nullable union (`Order?`) whose members
    /// and `null` `check_match_exhaustiveness_for` checks arms for.
    fn checked_nullable_union(&self, subject_type: &TypeExpr) -> bool {
        let TypeExpr::Optional(inner) = subject_type else {
            return false;
        };
        if !matches!(inner.as_ref(), TypeExpr::Union(_)) {
            return false;
        }
        let mut members = Vec::new();
        Self::flatten_union(inner, &mut members);
        if !members.contains(&TypeExpr::Null) {
            members.push(TypeExpr::Null);
        }
        self.checked_union_members(&TypeExpr::union_from(members))
            .is_some()
    }

    /// Whether a type arm whose type is (or has the member) `arm_member`
    /// takes every value of the union member `member`. The runtime matches
    /// a type arm on the value's own type, so `Int` takes no `Dec`, and
    /// `Map` no typed record.
    fn type_arm_member_takes(&self, arm_member: &TypeExpr, member: &TypeExpr) -> bool {
        match (arm_member.base(), member.base()) {
            (TypeExpr::Any, _) => true,
            (TypeExpr::Literal(a), TypeExpr::Literal(b)) => a == b,
            (TypeExpr::Null, TypeExpr::Null) => true,
            (TypeExpr::Int, TypeExpr::Int | TypeExpr::Literal(LiteralType::Int(_)))
            | (TypeExpr::Dec, TypeExpr::Dec | TypeExpr::Literal(LiteralType::Dec(_)))
            | (TypeExpr::Str, TypeExpr::Str | TypeExpr::Literal(LiteralType::Str(_)))
            | (TypeExpr::Bool, TypeExpr::Bool | TypeExpr::Literal(LiteralType::Bool(_)))
            | (TypeExpr::Bytes, TypeExpr::Bytes)
            | (TypeExpr::Vec(_), TypeExpr::Vec(_))
            | (TypeExpr::Map(_, _), TypeExpr::Map(_, _)) => true,
            _ => match (
                Self::type_expr_name(arm_member),
                Self::type_expr_name(member),
            ) {
                (Some(arm_name), Some(name)) => self.type_names_match(arm_name, name),
                _ => false,
            },
        }
    }

    /// Whether some arm of a first-match `match` takes every value its
    /// subject can have, so the match never falls through to null: a
    /// default or `Any` arm, a type arm naming the subject's type, `Result`
    /// arms taking both an `Ok` and an `Err`, or arms covering every
    /// variant or value of a closed enum or literal union (checked by
    /// `check_match_exhaustiveness_for`, which the caller ran first).
    fn match_takes_every_value(&self, subject_type: &TypeExpr, arms: &[&MatchArm]) -> bool {
        let subject_name = Self::type_expr_name(subject_type);
        let (mut takes_ok, mut takes_err) = (false, false);
        for arm in arms {
            if Self::is_default_arm(arm) {
                return true;
            }
            for (type_name, variant, value_literal) in Self::arm_atoms(arm) {
                if self.atom_names_result(type_name, variant) {
                    match variant.as_deref() {
                        Some("Ok") => takes_ok = true,
                        Some(_) => takes_err = true,
                        None => return true,
                    }
                    continue;
                }
                let Some(name) = type_name.as_deref() else {
                    continue;
                };
                if variant.is_some() || value_literal.is_some() {
                    continue;
                }
                if Self::short_type_name(name) == "Any"
                    || (subject_name.is_some_and(|subject| self.type_names_match(name, subject))
                        && !Self::type_admits_null(subject_type))
                {
                    return true;
                }
            }
        }
        if takes_ok && takes_err {
            return true;
        }
        // A lone `Result.Ok` arm takes no `Err`, which falls through to null.
        if takes_ok {
            return false;
        }
        let literal_union = self.literal_union_subject(subject_type);
        // A variant subject, or a union of records, enums or variants, whose
        // check passed: every value has an arm, `null` included. The check
        // of a nullable one (`Action.AddItem?`, `Order?`) requires an arm
        // for `null` too.
        if literal_union.is_none()
            && !takes_ok
            && (subject_name.is_some_and(|name| {
                (!Self::type_admits_null(subject_type)
                    || matches!(subject_type, TypeExpr::Optional(_)))
                    && self.variant_type_parts(name).is_some()
            }) || self.checked_union_members(subject_type).is_some()
                || self.checked_nullable_union(subject_type))
        {
            return true;
        }
        if Self::type_admits_null(subject_type) && !matches!(subject_type, TypeExpr::Optional(_)) {
            return false;
        }
        // A closed enum or literal union whose check passed.
        if let Some(subject) = literal_union {
            return !subject.is_open;
        }
        let declared = subject_name.and_then(|name| self.named_type_definition(name));
        declared.is_some_and(|td| td.is_enum && !td.enum_is_open)
            || declared.is_some_and(|td| td.is_enum)
                && arms.iter().any(|arm| {
                    Self::arm_atoms(arm).any(|(type_name, variant, _)| {
                        variant.is_none()
                            && type_name
                                .as_deref()
                                .zip(subject_name)
                                .is_some_and(|(name, subject)| self.type_names_match(name, subject))
                    })
                })
    }

    /// Whether a value of `ty` may be null: `T?`, or a union with `Null`.
    fn type_admits_null(ty: &TypeExpr) -> bool {
        match ty {
            TypeExpr::Optional(_) | TypeExpr::Null | TypeExpr::Literal(LiteralType::Null) => true,
            TypeExpr::Union(members) => members.iter().any(Self::type_admits_null),
            TypeExpr::Newtype(_, inner) => Self::type_admits_null(inner),
            _ => false,
        }
    }

    /// `unhandled-err` warning: a `Result.Ok` arm with no arm for an `Err`
    /// (`Result.Err`, `Result`, `Any` or a default arm). The `Ok` arm makes
    /// the match exhaustive by design, so an `Err` matches no arm and the
    /// match returns null, swallowing the error.
    fn warn_swallowed_err(&mut self, arms: &[&MatchArm], location: Option<ErrorLocation>) {
        let mut takes_ok = false;
        for arm in arms {
            if Self::is_default_arm(arm) {
                return;
            }
            for (type_name, variant, _) in Self::arm_atoms(arm) {
                if type_name
                    .as_deref()
                    .is_some_and(|name| Self::short_type_name(name) == "Any")
                {
                    return;
                }
                if self.atom_names_result(type_name, variant) {
                    match variant.as_deref() {
                        Some("Ok") => takes_ok = true,
                        // `Result =>` and `Result.Err =>` take an Err.
                        _ => return,
                    }
                }
            }
        }
        if !takes_ok || self.warned_at("unhandled-err", &location) {
            return;
        }
        self.errors.add_warning(CompilerError::Constraint {
            code: "unhandled-err",
            message: "this `match` has a `Result.Ok` arm but no arm for an `Err`, so an `Err` \
                      matches no arm and the match returns null"
                .to_string(),
            help: Some("add a `Result.Err` arm, or a `_` arm, to handle the error".to_string()),
            warning: true,
            location,
        });
    }

    /// The pattern atoms of a match arm: the arm's own, then each alternative
    /// of a union arm (`A | B =>`).
    fn arm_atoms(
        arm: &MatchArm,
    ) -> impl Iterator<Item = (&Option<String>, &Option<String>, &Option<Box<Value>>)> {
        std::iter::once((&arm.type_name, &arm.variant, &arm.value_literal)).chain(
            arm.alternatives
                .iter()
                .map(|alt| (&alt.type_name, &alt.variant, &alt.value_literal)),
        )
    }

    /// Whether a pattern atom is the core `Result`, `Result.Ok` or
    /// `Result.Err`, resolved as the compiler resolves it: a bare `Result`
    /// is the core one unless the namespace declares its own, and a
    /// qualified one only when its namespace, or the alias it uses, is
    /// `::hot::type`.
    fn atom_names_result(&self, type_name: &Option<String>, variant: &Option<String>) -> bool {
        let names_result = match type_name.as_deref().map(|name| name.rsplit_once('/')) {
            Some(Some((ns, "Result"))) => {
                self.context.resolve_alias(ns).map_or(ns, String::as_str) == "::hot::type"
            }
            Some(None) => {
                let local = format!("{}/Result", self.context.current_namespace);
                type_name.as_deref() == Some("Result") && !self.qualified_types.contains_key(&local)
            }
            _ => false,
        };
        names_result && variant.as_deref().is_none_or(|v| v == "Ok" || v == "Err")
    }

    /// Whether a pattern atom is `Result` or `Result.Ok`, which takes every
    /// `Ok` whatever value it holds.
    fn atom_takes_every_ok(&self, type_name: &Option<String>, variant: &Option<String>) -> bool {
        self.atom_names_result(type_name, variant) && variant.as_deref() != Some("Err")
    }

    /// The return type declared by the function a `match` subject or a
    /// bound value calls (`f(x)`, `::alias/f(x)`, `x |> f()`, or a var
    /// import of one), resolved in the callee's own namespace. `None` when
    /// the callee or the called arity is unknown, or that arity declares no
    /// return type, and when the subject reads a path off the result
    /// (`f(x).field`).
    fn declared_call_return_type(&mut self, subject: &Value) -> Option<TypeExpr> {
        let (fn_call, piped) = match subject {
            Value::FnCall(fn_call) => (fn_call, 0),
            Value::Flow(flow) if flow.flow_type == FlowType::Pipe && flow.expressions.len() > 1 => {
                match flow.expressions.last() {
                    Some(Value::FnCall(fn_call)) => (fn_call, 1),
                    _ => return None,
                }
            }
            _ => return None,
        };
        if fn_call.result_path.is_some() {
            return None;
        }
        self.declared_return_type(fn_call, piped)
    }

    /// The type an untyped binding of `value` records. User function calls
    /// infer as `Any`, so a binding of one takes the type the callee
    /// declares it returns, as an annotation would give it. A declared
    /// `Result` stays `Any`: the binding holds the Result, and consuming it
    /// gives a value the declaration does not name. So does a union with a
    /// built-in member (`Str | Vec | Map`, `Int | Dec`): core functions
    /// declare those for every input they take, so the binding would fail
    /// checks the value it holds passes.
    fn untyped_binding_type(&mut self, value: &Value, inferred: TypeExpr) -> TypeExpr {
        let TypeExpr::Any = inferred else {
            return inferred;
        };
        match self.declared_call_return_type(value) {
            Some(TypeExpr::Union(members))
                if members
                    .iter()
                    .any(|m| Self::names_result(m) || Self::is_builtin_type(m)) =>
            {
                TypeExpr::Any
            }
            Some(declared) if !Self::names_result(&declared) => declared,
            _ => TypeExpr::Any,
        }
    }

    /// Whether `ty` is a built-in value type rather than a declared one
    /// (a named type, a record shape or a literal).
    fn is_builtin_type(ty: &TypeExpr) -> bool {
        match ty {
            TypeExpr::Int
            | TypeExpr::Dec
            | TypeExpr::Str
            | TypeExpr::Bool
            | TypeExpr::Vec(_)
            | TypeExpr::Map(_, _)
            | TypeExpr::Bytes
            | TypeExpr::Byte
            | TypeExpr::Any
            | TypeExpr::Function(_, _) => true,
            TypeExpr::Optional(inner) | TypeExpr::Newtype(_, inner) => Self::is_builtin_type(inner),
            _ => false,
        }
    }

    /// The return type the callee of `fn_call` declares for the called
    /// arity, resolved in the callee's own namespace. `piped` counts an
    /// argument a pipe supplies ahead of the written ones.
    fn declared_return_type(&mut self, fn_call: &FnCall, piped: usize) -> Option<TypeExpr> {
        let mut qualified = match &*fn_call.function {
            Value::Ref(Ref::Var(var_ref)) if var_ref.var.deep_path.is_none() => {
                let name = var_ref.var.sym.name();
                if self.context.is_shadowing_local(name) {
                    return None;
                }
                // A name declared in this namespace wins over a core one.
                let local = format!("{}/{}", self.context.current_namespace, name);
                if self.qualified_variables.contains_key(&local) {
                    local
                } else {
                    self.core_variables.get(name)?.last()?.clone()
                }
            }
            Value::Ref(Ref::Ns(ns_ref)) => {
                Self::qualified_ns_ref_name(ns_ref, self.context.current_aliases_ref())?
            }
            _ => return None,
        };
        // Follow var imports to the function they name; the bound guards
        // against an import cycle.
        let mut hops = 0;
        let (namespace, arities) = loop {
            match self.declared_functions.get(&qualified)? {
                DeclaredFunction::Arities { namespace, arities } => break (namespace, arities),
                DeclaredFunction::Import(target) if hops < 16 => {
                    qualified = target.clone();
                    hops += 1;
                }
                DeclaredFunction::Import(_) => return None,
            }
        };
        let arg_count = fn_call.args.len() + piped;
        // Every overload the argument count fits, variadic ones included,
        // may run: dispatch picks one by argument type at run time, so
        // their declared return types only count when they agree.
        let mut fitting = arities.iter().filter(|a| {
            if a.variadic {
                arg_count + 1 >= a.params
            } else {
                a.params == arg_count
            }
        });
        let arity = fitting.next()?;
        if fitting.any(|a| a.return_type != arity.return_type) {
            return None;
        }
        let return_type = arity.return_type.clone()?;
        let namespace = namespace.clone();
        Some(self.parse_type_annotation_in(&return_type, &namespace))
    }

    /// Parse `annotation` the way `namespace` resolves it (its own types and
    /// aliases). Diagnostics are dropped: the declaration reports its own.
    fn parse_type_annotation_in(&mut self, annotation: &str, namespace: &str) -> TypeExpr {
        let aliases = self
            .namespace_aliases
            .get(namespace)
            .cloned()
            .unwrap_or_default();
        let saved_namespace =
            std::mem::replace(&mut self.context.current_namespace, namespace.to_string());
        let saved_aliases = std::mem::replace(&mut self.context.current_aliases, aliases);
        let (errors, warnings) = (self.errors.errors.len(), self.errors.warnings.len());
        let parsed = self.parse_type_annotation(annotation, None);
        self.errors.errors.truncate(errors);
        self.errors.warnings.truncate(warnings);
        self.context.current_namespace = saved_namespace;
        self.context.current_aliases = saved_aliases;
        parsed
    }

    /// Describe a `match` subject typed as a literal union (`Severity`,
    /// `Severity?`, `"a" | "b"`), or `None` for any other subject.
    ///
    /// Annotations resolve a named literal union to its bare member union,
    /// dropping the name, so an unnamed union takes the name and openness
    /// of a declared literal union with the same members.
    fn literal_union_subject(&self, subject_type: &TypeExpr) -> Option<LiteralUnionSubject> {
        let mut members = Vec::new();
        let mut is_open = false;
        if !self.collect_literal_members(subject_type, &mut members, &mut is_open)
            || !members.iter().any(|m| *m != LiteralType::Null)
        {
            return None;
        }
        let (base, nullable) = match subject_type {
            TypeExpr::Optional(inner) => (inner.as_ref(), true),
            other => (other, false),
        };
        let base_name = match base {
            TypeExpr::Named(name) => Self::short_type_name(name),
            _ => {
                let base_members: Vec<LiteralType> = if nullable {
                    members
                        .iter()
                        .filter(|m| **m != LiteralType::Null)
                        .cloned()
                        .collect()
                } else {
                    members.clone()
                };
                match self.declared_literal_union(&base_members) {
                    Some((name, open)) => {
                        is_open |= open;
                        name
                    }
                    None => base.to_string(),
                }
            }
        };
        Some(LiteralUnionSubject {
            name: if nullable {
                format!("{}?", base_name)
            } else {
                base_name
            },
            members,
            is_open,
        })
    }

    /// Flatten a literal-union type into `members`, setting `is_open` when
    /// any part is an open literal union. Returns false for a type with a
    /// non-literal part (`Str | "a"`, `Int?`, a struct, ...).
    fn collect_literal_members(
        &self,
        t: &TypeExpr,
        members: &mut Vec<LiteralType>,
        is_open: &mut bool,
    ) -> bool {
        fn push(members: &mut Vec<LiteralType>, lit: LiteralType) {
            if !members.contains(&lit) {
                members.push(lit);
            }
        }
        match t {
            TypeExpr::Literal(lit) => push(members, lit.clone()),
            TypeExpr::Null => push(members, LiteralType::Null),
            TypeExpr::Newtype(_, inner) => {
                return self.collect_literal_members(inner, members, is_open);
            }
            TypeExpr::Optional(inner) => {
                if !self.collect_literal_members(inner, members, is_open) {
                    return false;
                }
                push(members, LiteralType::Null);
            }
            TypeExpr::Named(name) => match self.literal_union_def(name) {
                Some(td) => {
                    *is_open |= td.is_open;
                    for lit in &td.literal_members {
                        push(members, lit.clone());
                    }
                }
                _ => return false,
            },
            TypeExpr::Union(parts) => {
                let mut own = Vec::new();
                for part in parts.iter() {
                    if !self.collect_literal_members(part, &mut own, is_open) {
                        return false;
                    }
                }
                // A resolved open alias arrives here as a bare union.
                if let Some((_, true)) = self.declared_literal_union(&own) {
                    *is_open = true;
                }
                for lit in own {
                    push(members, lit);
                }
            }
            _ => return false,
        }
        true
    }

    /// The literal-union definition `name` refers to, resolved as
    /// [`Self::named_type_definition`] resolves it.
    fn literal_union_def(&self, name: &str) -> Option<&TypeDefinition> {
        self.named_type_definition(name)
            .filter(|td| td.is_literal_union && !td.is_enum && !td.is_struct)
    }

    /// The declared literal union whose members are exactly `members`, as
    /// `(short name, is_open)`. An open match wins, so an ambiguous union is
    /// never checked as closed; otherwise the first name in sort order wins.
    fn declared_literal_union(&self, members: &[LiteralType]) -> Option<(String, bool)> {
        self.context
            .types
            .iter()
            // Qualified entries only: short-name entries merge namespaces.
            .filter(|(name, td)| {
                name.contains('/')
                    && td.is_literal_union
                    && td.literal_members.len() == members.len()
                    && members.iter().all(|m| td.literal_members.contains(m))
            })
            .map(|(name, td)| (Self::short_type_name(name), td.is_open))
            .min_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)))
    }

    /// Exhaustiveness for a `match` on a closed literal union: every member
    /// needs a value arm unless a default, `Any`, or covering type arm
    /// handles the rest. An open literal union can gain members from other
    /// declarations, so it isn't checked here.
    fn check_literal_union_exhaustiveness(
        &mut self,
        subject: LiteralUnionSubject,
        arms: &[&MatchArm],
        location: Option<ErrorLocation>,
    ) {
        if subject.is_open {
            return;
        }
        let mut covered = vec![false; subject.members.len()];
        for arm in arms {
            let is_default = arm.type_name.is_none()
                && arm.variant.is_none()
                && arm.value_literal.is_none()
                && arm.alternatives.is_empty();
            if is_default {
                return;
            }
            // The literals of an arm that names nothing else, when the
            // subject has none of them.
            let mut unknown: Option<Vec<String>> = Some(Vec::new());
            for (type_name, variant, value_literal) in Self::arm_atoms(arm) {
                if let Some(literal) = value_literal {
                    let Value::Val(val, _) = literal.as_ref() else {
                        unknown = None;
                        continue;
                    };
                    let mut matched = false;
                    for (i, member) in subject.members.iter().enumerate() {
                        if Self::literal_equals_val(member, val) {
                            covered[i] = true;
                            matched = true;
                        }
                    }
                    // A check for null is common, whatever is declared.
                    match (Self::compared_literal(literal), &mut unknown) {
                        (Some(lit), Some(unknown)) if !matched && lit != LiteralType::Null => {
                            unknown.push(lit.to_string());
                        }
                        _ => unknown = None,
                    }
                    continue;
                }
                unknown = None;
                let (Some(type_name), None) = (type_name, variant) else {
                    continue;
                };
                let short = Self::short_type_name(type_name);
                if short == "Any" {
                    return;
                }
                // A type arm naming another literal union (a sub-union, a
                // union of them, or a homonym with the same members) covers
                // the members it shares with the subject.
                let namespace = self.context.current_namespace.clone();
                let arm_type = self.parse_type_annotation_in(type_name, &namespace);
                let mut arm_members = Vec::new();
                let mut arm_open = false;
                if !self.collect_literal_members(&arm_type, &mut arm_members, &mut arm_open) {
                    arm_members.clear();
                }
                for (i, member) in subject.members.iter().enumerate() {
                    if arm_members.contains(member) {
                        covered[i] = true;
                    }
                    let kind = match member {
                        LiteralType::Str(_) => "Str",
                        LiteralType::Int(_) => "Int",
                        LiteralType::Dec(_) => "Dec",
                        LiteralType::Bool(_) => "Bool",
                        LiteralType::Null => "Null",
                    };
                    // A type arm naming the subject's union covers it
                    // through `arm_members`: the name resolves here, so a
                    // same-named union of another namespace covers nothing.
                    if short == kind {
                        covered[i] = true;
                    }
                }
            }
            if let Some(unknown) = unknown.filter(|unknown| !unknown.is_empty()) {
                self.warn_literal_arm_never_matches(arm, &unknown, &subject);
            }
        }
        let missing: Vec<String> = subject
            .members
            .iter()
            .zip(&covered)
            .filter(|(_, covered)| !**covered)
            .map(|(member, _)| member.to_string())
            .collect();
        if !missing.is_empty() {
            self.errors.add(CompilerError::NonExhaustiveMatch {
                enum_name: subject.name,
                missing_variants: missing,
                subject: MatchSubject::LiteralUnion,
                location,
            });
        }
    }

    /// Whether a match arm's literal value equals a literal-union member,
    /// mirroring the runtime's equality test for value arms.
    fn literal_equals_val(member: &LiteralType, val: &Val) -> bool {
        match (member, val) {
            (LiteralType::Str(a), Val::Str(b)) => a.as_str() == &**b,
            (LiteralType::Int(a), Val::Int(b)) => a == b,
            (LiteralType::Dec(a), Val::Dec(b)) => a.parse::<fastnum::D256>().is_ok_and(|a| a == *b),
            (LiteralType::Bool(a), Val::Bool(b)) => a == b,
            (LiteralType::Null, Val::Null) => true,
            _ => false,
        }
    }

    /// Register the metadata the type checker needs to reason about a
    /// `TypeDef` declaration: enum variants/payloads, the declaring
    /// namespace, openness, and (for literal-union aliases) accumulated
    /// members across re-declarations. Used by both the pre-pass
    /// (`register_top_level_value`) and the main check pass
    /// (`process_type_definition`).
    ///
    /// Behavior when the short name already has an entry:
    /// - For an **open enum** declaration we merge variant sets so that
    ///   variants enrolled via `Source -> Enum.X` arrows from earlier in
    ///   the pass aren't lost.
    /// - For a **closed enum** declaration we **replace** the variant set
    ///   with what's declared. Two unrelated enums in different namespaces
    ///   that happen to share a short name (e.g. core `Result` vs a local
    ///   `Result enum { OkVal, ErrVal }` in a test file) would otherwise
    ///   merge into a bogus combined variant set that breaks exhaustiveness
    ///   checking everywhere. Last-write-wins is order-dependent but
    ///   mirrors how short-name lookups already resolve elsewhere.
    /// - For an **open literal union** in the same namespace we
    ///   accumulate (and dedup) members across declarations. A different
    ///   namespace with the same short name resets the accumulator so
    ///   unrelated `Fruit` types stay independent.
    ///
    /// `src` is the source span of the declaration (typically the
    /// `Var.src` from the wrapping `Var`); it's used for diagnostic
    /// locations on `OpenLiteralUnionMismatch` errors. May be `None`
    /// when called from contexts that don't carry a `Var`.
    fn register_enum_metadata(
        &mut self,
        short: &str,
        ns_str: &str,
        type_def: &crate::lang::ast::TypeDef,
        src: Option<&Source>,
    ) {
        let is_enum = type_def.variants.is_some();
        let is_struct = type_def.fields.is_some();
        let mut struct_fields = AHashMap::new();
        if let Some(fields) = &type_def.fields {
            for field in fields {
                struct_fields.insert(
                    field.name.name().to_string(),
                    self.ast_type_to_type_expr_in_namespace(&field.type_expr, ns_str),
                );
            }
        }
        let mut variants = AHashSet::new();
        let mut payloads: AHashMap<String, String> = AHashMap::new();
        if let Some(vs) = &type_def.variants {
            for v in vs {
                let name = v.name.name().to_string();
                variants.insert(name.clone());
                if let Some(payload) = &v.type_ref {
                    payloads.insert(name, payload.clone());
                }
            }
        }

        // Literal-union accumulation: detect literal-union aliases, then
        // accumulate members across multiple top-level declarations of the
        // same short name in the same namespace. Diagnose openness
        // mismatches and the `open`-on-non-literal misuse before mutating
        // the entry so the user gets a clean error.
        let lit_members = type_def
            .type_alias
            .as_ref()
            .map(Self::extract_literal_members)
            .unwrap_or_default();
        let alias_is_literal_union = !lit_members.is_empty();
        let alias_present = type_def.type_alias.is_some();

        if type_def.is_open && alias_present && !alias_is_literal_union {
            self.add_open_union_mismatch(
                short,
                "the `open` modifier only applies to literal unions \
                     (e.g. `\"a\" | \"b\"` or `1 | 2 | 3`); this alias is not a literal union"
                    .to_string(),
                src,
            );
        }

        // `context.types` is keyed by short name and is global across
        // namespaces, so two distinct types named `Fruit` in different
        // namespaces share the same entry. We only consider the existing
        // entry "the same logical type" when its declaring namespace
        // matches the current one; cross-namespace short-name collisions
        // are treated as independent declarations (consistent with the
        // long-standing behavior for variants/payloads above).
        let same_ns_existing = self
            .context
            .types
            .get(short)
            .map(|td| td.declaring_namespace == ns_str || td.declaring_namespace.is_empty())
            .unwrap_or(false);

        // Pre-check openness mismatch *before* taking the entry mutably
        // so the diagnostic uses the previous (existing) state. Only
        // applies within the same namespace — a different module
        // declaring its own `Fruit` is its own type.
        if alias_is_literal_union
            && same_ns_existing
            && let Some(existing) = self.context.types.get(short)
            && existing.is_literal_union
            && existing.is_open != type_def.is_open
        {
            let msg = if existing.is_open {
                format!(
                    "this declaration is closed but `{}` was already declared as `open`; \
                     drop `open` from the original or add `open` here",
                    short
                )
            } else {
                format!(
                    "this declaration uses `open` but `{}` was already declared as closed; \
                     add `open` to the original or drop it here",
                    short
                )
            };
            self.add_open_union_mismatch(short, msg, src);
        }

        {
            let entry = self.context.types.entry(short.to_string()).or_default();
            entry.is_open = entry.is_open || type_def.is_open;
            entry.enum_is_open = entry.enum_is_open || (is_enum && type_def.is_open);
            entry.is_enum = entry.is_enum || is_enum;
            if is_struct {
                entry.is_struct = true;
                entry.fields = struct_fields.clone();
            }
            // Remember where this type was declared so the FQN resolver can
            // namespace-qualify bare payload references (`Triangle` in
            // `Tri(Triangle)`) the same way the user-facing checks do.
            // First-writer wins — re-registration during the second pass
            // shouldn't clobber the original declaring namespace.
            if entry.declaring_namespace.is_empty() {
                entry.declaring_namespace = ns_str.to_string();
            }

            if alias_is_literal_union {
                // If the previous entry came from a different namespace,
                // treat this as a fresh registration: drop the prior literal
                // state so members from the unrelated type don't bleed into
                // this one's accumulator.
                if !same_ns_existing {
                    entry.literal_members.clear();
                    entry.is_open = type_def.is_open;
                    entry.declaring_namespace = ns_str.to_string();
                }
                entry.is_literal_union = true;
                // Accumulate members in declaration order, deduping. This
                // makes re-extending with an existing literal a no-op rather
                // than an error, which matches the user's intuition (an
                // extension that includes already-known members is harmless).
                for lit in &lit_members {
                    if !entry.literal_members.contains(lit) {
                        entry.literal_members.push(lit.clone());
                    }
                }
            }

            if is_enum && !type_def.is_open {
                entry.variants = variants.clone();
                entry.variant_payloads = payloads.clone();
            } else {
                for v in &variants {
                    entry.variants.insert(v.clone());
                }
                for (k, v) in &payloads {
                    entry.variant_payloads.insert(k.clone(), v.clone());
                }
            }
        }

        let qualified = format!("{}/{}", ns_str, short);
        let entry = self.context.types.entry(qualified).or_default();
        entry.is_open = entry.is_open || type_def.is_open;
        entry.enum_is_open = entry.enum_is_open || (is_enum && type_def.is_open);
        entry.is_enum = entry.is_enum || is_enum;
        entry.is_struct = entry.is_struct || is_struct;
        if is_struct {
            entry.fields = struct_fields;
        }
        if entry.declaring_namespace.is_empty() {
            entry.declaring_namespace = ns_str.to_string();
        }
        if alias_is_literal_union {
            entry.is_literal_union = true;
            for lit in lit_members {
                if !entry.literal_members.contains(&lit) {
                    entry.literal_members.push(lit);
                }
            }
        }
        if is_enum && !type_def.is_open {
            entry.variants = variants;
            entry.variant_payloads = payloads;
        } else {
            for v in variants {
                entry.variants.insert(v);
            }
            for (k, v) in payloads {
                entry.variant_payloads.insert(k, v);
            }
        }
    }

    /// Build a resolved `TypeExpr` from an accumulated literal-member set.
    /// Single-member sets resolve to a bare `Literal(…)`; multi-member
    /// sets to a `Union([Literal(…), …])`. Empty sets shouldn't occur in
    /// practice (an entry isn't marked `is_literal_union` until at least
    /// one member has been recorded), but for robustness we collapse the
    /// empty case to `Never`.
    /// `OpenLiteralUnionMismatch`, once per type and message: a declaration
    /// is registered by the pre-pass, with its location, and again when the
    /// namespace is checked, without one.
    fn add_open_union_mismatch(&mut self, short: &str, message: String, src: Option<&Source>) {
        let reported = self.errors.errors.iter().any(|e| {
            matches!(e, CompilerError::OpenLiteralUnionMismatch { type_name, message: m, .. }
                if type_name == short && *m == message)
        });
        if reported {
            return;
        }
        let location = src.map(|s| self.source_to_error_location(s));
        self.errors.add(CompilerError::OpenLiteralUnionMismatch {
            type_name: short.to_string(),
            message,
            location,
        });
    }

    fn literal_members_to_type_expr(members: &[LiteralType]) -> TypeExpr {
        match members {
            [] => TypeExpr::Never,
            [only] => TypeExpr::Literal(only.clone()),
            many => TypeExpr::Union(
                many.iter()
                    .map(|lit| TypeExpr::Literal(lit.clone()))
                    .collect(),
            ),
        }
    }

    /// Extract literal members from a type-alias `TypeExpr` if it's a
    /// pure literal union (`Literal | Literal | …`) or a single literal.
    /// Returns an empty vec for any non-literal-union shape, signalling
    /// "not a literal-union alias" to the caller.
    fn extract_literal_members(alias: &crate::lang::ast::TypeExpr) -> Vec<LiteralType> {
        use crate::lang::ast as a;
        fn convert(lit: &a::LiteralType) -> LiteralType {
            match lit {
                a::LiteralType::Str(s) => LiteralType::Str(s.clone()),
                a::LiteralType::Int(n) => LiteralType::Int(*n),
                a::LiteralType::Dec(d) => LiteralType::Dec(d.clone()),
                a::LiteralType::Bool(b) => LiteralType::Bool(*b),
                a::LiteralType::Null => LiteralType::Null,
            }
        }
        match alias {
            a::TypeExpr::Literal(lit) => vec![convert(lit)],
            a::TypeExpr::Union(members) => {
                let mut out = Vec::with_capacity(members.len());
                for m in members {
                    if let a::TypeExpr::Literal(lit) = m {
                        out.push(convert(lit));
                    } else {
                        // Mixed shape (e.g. `"a" | Int`) is not a pure
                        // literal union; bail out so we don't mark this
                        // entry as a literal-union accumulator.
                        return Vec::new();
                    }
                }
                out
            }
            _ => Vec::new(),
        }
    }

    /// Register `TypeDef`s and `TypeImplementation`s found while walking
    /// inside function/lambda/flow bodies. Unlike `register_top_level_value`,
    /// there's no paired `Var` here, so we use the type's own `name` and
    /// don't auto-import via `core: true` (locally scoped types are intended
    /// to stay local). The name is the type's alone (see the compiler's
    /// `local_names`), so the type is registered as a top-level one is.
    fn register_nested_value(&mut self, ns_str: &str, value: &Value, src: Option<&Source>) {
        match value {
            Value::TypeDef(type_def) => {
                let short = type_def.name.name().to_string();

                // Open literal-union *extensions* must live at top level.
                // A literal-union TypeDef found inside a function body
                // that targets an existing top-level type would otherwise
                // silently extend that type from a non-top-level scope,
                // which makes the membership set hard to reason about.
                // Reject the construct with a clear diagnostic; users who
                // want a fresh local literal alias can keep it closed.
                if type_def.is_open
                    && type_def.type_alias.is_some()
                    && !Self::extract_literal_members(type_def.type_alias.as_ref().unwrap())
                        .is_empty()
                {
                    let location = src.map(|s| self.source_to_error_location(s));
                    let duplicate = self.errors.errors.iter().any(|e| {
                        matches!(e, CompilerError::OpenLiteralUnionMismatch { type_name, location: l, .. }
                            if *type_name == short && *l == location)
                    });
                    if !duplicate {
                        self.errors.add(CompilerError::OpenLiteralUnionMismatch {
                            type_name: short.clone(),
                            message: "open literal-union extensions must be at top level; \
                                      declare or extend the union outside any function body"
                                .to_string(),
                            location,
                        });
                    }
                }

                self.register_type_declaration(ns_str, &short, type_def, src);

                if let Some(impls) = &type_def.implementations {
                    for ti in impls {
                        // Nested arrows mutate the global implementation
                        // registry, so they're a hidden global side effect
                        // (same concern as open literal-union extensions:
                        // any declaration with cross-function effects must
                        // be top-level). Reject the construct and skip
                        // registration to keep the registry clean.
                        self.report_nested_arrow(ti);
                    }
                }
            }
            Value::TypeImplementation(ti) => self.report_nested_arrow(ti),
            _ => {}
        }
    }

    /// Report an arrow declared inside a body, once however often the body
    /// is walked.
    fn report_nested_arrow(&mut self, arrow: &crate::lang::ast::TypeImplementation) {
        if self.is_nested_arrow(arrow) {
            return;
        }
        let location = arrow.src.as_ref().map(|s| self.source_to_error_location(s));
        self.errors.add(CompilerError::NestedTypeImplementation {
            source_type: arrow.source_type.clone(),
            target_type: arrow.target_type.clone(),
            location,
        });
    }

    /// Whether `arrow` has been reported as declared inside a body.
    fn is_nested_arrow(&self, arrow: &crate::lang::ast::TypeImplementation) -> bool {
        let location = arrow.src.as_ref().map(|s| self.source_to_error_location(s));
        self.errors.errors.iter().any(|e| {
            matches!(e, CompilerError::NestedTypeImplementation { source_type, target_type, location: l }
                if *source_type == arrow.source_type
                    && *target_type == arrow.target_type
                    && *l == location)
        })
    }

    /// If a `Value` is a bare literal, return its corresponding `LiteralType`
    /// wrapped in a `TypeExpr`. Used for contextual inference at call sites so
    /// that `pick-fruit("apple")` typechecks against `"apple" | "banana"` even
    /// though `"apple"` is also a valid `Str`.
    fn literal_type_of_value(value: &Value) -> Option<TypeExpr> {
        match value {
            Value::Val(val, _) => match val {
                Val::Str(s) => Some(TypeExpr::Literal(LiteralType::Str(s.to_string()))),
                Val::Int(n) => Some(TypeExpr::Literal(LiteralType::Int(*n))),
                Val::Bool(b) => Some(TypeExpr::Literal(LiteralType::Bool(*b))),
                Val::Null => Some(TypeExpr::Literal(LiteralType::Null)),
                _ => None,
            },
            _ => None,
        }
    }

    /// The literal an `eq` / `ne` operand writes, a Dec one included.
    fn compared_literal(value: &Value) -> Option<LiteralType> {
        match value {
            Value::Val(Val::Dec(d), _) => Some(LiteralType::Dec(d.to_string())),
            _ => match Self::literal_type_of_value(value) {
                Some(TypeExpr::Literal(lit)) => Some(lit),
                _ => None,
            },
        }
    }

    /// Whether `value` is a Str, Int, Dec, or Bool literal, whose type is
    /// exact. `null` is left out: the runtime accepts it for parameters not
    /// marked `?`, and overloads rely on that to delegate with `null`
    /// defaults.
    fn is_scalar_literal(value: &Value) -> bool {
        matches!(
            value,
            Value::Val(Val::Str(_) | Val::Int(_) | Val::Dec(_) | Val::Bool(_), _)
        )
    }

    /// Whether a call argument is a literal whose type is exact: a scalar
    /// literal, or a Vec or Map literal. The entries of a composite literal
    /// that aren't literals infer as `Any`, which every type takes, so only
    /// what the literal itself writes can rule out a parameter.
    fn is_literal_argument(value: &Value) -> bool {
        Self::is_scalar_literal(value) || matches!(value, Value::Val(Val::Vec(_) | Val::Map(_), _))
    }

    /// Whether an argument's type is certain even inside a body, where
    /// inference has gaps (see `in_fn_body`): a literal's, a parameter's
    /// declared scalar type, or a value of a declared record, enum or
    /// variant type. Such a value is built by its constructor or checked at
    /// a parameter that declares its type, and the runtime checks it by
    /// name. A type read as a value (its constructor) and a matched value
    /// read through its variant's payload are not definite.
    fn is_definite_argument(&self, value: Option<&Value>, actual: &TypeExpr) -> bool {
        if value.is_some_and(Self::is_literal_argument) {
            return true;
        }
        if value.is_some_and(|value| self.reads_type(value)) {
            return false;
        }
        if let Some(Value::Ref(Ref::Var(var_ref))) = value
            && var_ref.var.deep_path.is_none()
            && self
                .read_through_names
                .iter()
                .any(|name| name == var_ref.var.sym.name())
        {
            return false;
        }
        // A parameter declared with a scalar type holds that type: the
        // call checked it.
        if let Some(Value::Ref(Ref::Var(var_ref))) = value
            && var_ref.var.deep_path.is_none()
            && let Some(declared) = self.context.get_parameter_type(var_ref.var.sym.name())
            && matches!(
                declared,
                TypeExpr::Str | TypeExpr::Int | TypeExpr::Dec | TypeExpr::Bool | TypeExpr::Bytes
            )
        {
            return true;
        }
        self.is_nominal_type(actual)
    }

    /// Whether `actual` is a declared record, enum or variant type, or one
    /// of constructors only, whose values carry its tag: the runtime checks
    /// them by name.
    fn is_nominal_type(&self, actual: &TypeExpr) -> bool {
        let name = match actual {
            TypeExpr::Named(name) => name,
            TypeExpr::Record {
                type_name: Some(name),
                nominal: true,
                ..
            } => name,
            _ => return false,
        };
        if Self::names_result(actual) {
            return false;
        }
        self.variant_type_parts(name).is_some()
            || self
                .named_type_definition(name)
                .is_some_and(|td| td.is_struct || td.is_enum)
            // A type of constructors only (`Ship type fn (t: Str): Ship`)
            // tags what its constructors build.
            || self.declared_type_fqn(name).is_some_and(|fqn| {
                self.custom_constructors.contains(&fqn)
                    && matches!(self.qualified_types.get(&fqn), Some(TypeExpr::Named(own)) if *own == fqn)
            })
    }

    /// Whether a value of `actual`, an enum, may be a variant `expected`
    /// names: `Action` where `Action.AddItem` is taken.
    fn enum_may_be_variant(&self, actual: &TypeExpr, expected: &TypeExpr) -> bool {
        let name = match actual {
            TypeExpr::Named(name) => name,
            TypeExpr::Record {
                type_name: Some(name),
                ..
            } => name,
            _ => return false,
        };
        if !self
            .named_type_definition(name)
            .is_some_and(|td| td.is_enum)
        {
            return false;
        }
        let Some(enum_fqn) = self.declared_type_fqn(name) else {
            return false;
        };
        fn names_variant_of(checker: &TypeChecker, t: &TypeExpr, enum_fqn: &str) -> bool {
            match t {
                TypeExpr::Named(name) => checker
                    .variant_type_parts(name)
                    .is_some_and(|(owner, _)| owner == enum_fqn),
                TypeExpr::Optional(inner) | TypeExpr::Newtype(_, inner) => {
                    names_variant_of(checker, inner, enum_fqn)
                }
                TypeExpr::Union(members) => members
                    .iter()
                    .any(|m| names_variant_of(checker, m, enum_fqn)),
                _ => false,
            }
        }
        names_variant_of(self, expected, &enum_fqn)
    }

    /// The type a parameter's name holds in the body: a rest parameter
    /// (`...nums: Int`) holds a Vec of what it declares.
    fn bound_parameter_type(
        args: &crate::lang::ast::FnArgs,
        arg: &crate::lang::ast::FnArg,
        declared: TypeExpr,
    ) -> TypeExpr {
        if args.variadic && args.args.last().is_some_and(|last| std::ptr::eq(last, arg)) {
            TypeExpr::Vec(Arc::new(declared))
        } else {
            declared
        }
    }

    /// Whether `value` reads a type itself, which as a value is its
    /// constructor: `Mount` bound to `::hot::box/BoxMount`, passed where a
    /// function is taken. It infers as the type it constructs.
    fn reads_type(&self, value: &Value) -> bool {
        let namespace = self.context.current_namespace.as_str();
        let qualified = match value {
            Value::Ref(Ref::Var(var_ref)) if var_ref.var.deep_path.is_none() => {
                let name = var_ref.var.sym.name();
                if self.context.is_shadowing_local(name) {
                    return false;
                }
                self.qualified_type_name(name, namespace)
            }
            Value::Ref(Ref::Ns(ns_ref)) => {
                let Some(name) =
                    Self::qualified_ns_ref_name(ns_ref, self.context.current_aliases_ref())
                else {
                    return false;
                };
                self.qualified_type_name(&name, namespace)
            }
            _ => return false,
        };
        self.qualified_types.contains_key(&qualified) || self.type_imports.contains_key(&qualified)
    }

    /// Convert the parser's `ast::TypeExpr` to the type-checker's `TypeExpr`.
    /// The two enums cover the same conceptual ground but were defined
    /// independently; this bridge lets us reuse alias info that the parser
    /// has already resolved (e.g. `Fruit type "a" | "b"` arrives here as a
    /// `Union([Literal(Str("a")), Literal(Str("b"))])` and we want it as the
    /// equivalent type-checker shape).
    fn ast_type_to_type_expr(expr: &crate::lang::ast::TypeExpr) -> TypeExpr {
        use crate::lang::ast as a;
        match expr {
            a::TypeExpr::Any => TypeExpr::Any,
            a::TypeExpr::Builtin(b) => match b {
                a::BuiltinType::Str => TypeExpr::Str,
                a::BuiltinType::Int => TypeExpr::Int,
                a::BuiltinType::Dec => TypeExpr::Dec,
                a::BuiltinType::Bool => TypeExpr::Bool,
                a::BuiltinType::Null => TypeExpr::Null,
                a::BuiltinType::Vec => TypeExpr::Vec(Arc::new(TypeExpr::Any)),
                a::BuiltinType::Map => {
                    TypeExpr::Map(Arc::new(TypeExpr::Any), Arc::new(TypeExpr::Any))
                }
            },
            a::TypeExpr::Simple(name) | a::TypeExpr::Named(name) => {
                // Stay symbolic; the resolver will look it up against
                // `qualified_types` when needed for compatibility checks.
                TypeExpr::Named(name.clone())
            }
            a::TypeExpr::Generic(name, params) => match (name.as_str(), params.as_slice()) {
                ("Vec", [inner]) => TypeExpr::Vec(Arc::new(Self::ast_type_to_type_expr(inner))),
                ("Map", [k, v]) => TypeExpr::Map(
                    Arc::new(Self::ast_type_to_type_expr(k)),
                    Arc::new(Self::ast_type_to_type_expr(v)),
                ),
                // `Fn<A, B, R>`, as `parse_type_annotation` reads it.
                (name, [params @ .., ret]) if Self::short_type_name(name) == "Fn" => {
                    TypeExpr::Function(
                        params.iter().map(Self::ast_type_to_type_expr).collect(),
                        Arc::new(Self::ast_type_to_type_expr(ret)),
                    )
                }
                _ => TypeExpr::Generic(
                    name.clone(),
                    params.iter().map(Self::ast_type_to_type_expr).collect(),
                ),
            },
            a::TypeExpr::Union(variants) => {
                TypeExpr::Union(variants.iter().map(Self::ast_type_to_type_expr).collect())
            }
            a::TypeExpr::Optional(inner) => {
                TypeExpr::Optional(Arc::new(Self::ast_type_to_type_expr(inner)))
            }
            a::TypeExpr::Literal(lit) => TypeExpr::Literal(match lit {
                a::LiteralType::Str(s) => LiteralType::Str(s.clone()),
                a::LiteralType::Int(n) => LiteralType::Int(*n),
                a::LiteralType::Dec(d) => LiteralType::Dec(d.clone()),
                a::LiteralType::Bool(b) => LiteralType::Bool(*b),
                a::LiteralType::Null => LiteralType::Null,
            }),
        }
    }

    fn ast_type_to_type_expr_in_namespace(
        &self,
        expr: &crate::lang::ast::TypeExpr,
        ns_str: &str,
    ) -> TypeExpr {
        use crate::lang::ast as a;
        match expr {
            a::TypeExpr::Simple(name) | a::TypeExpr::Named(name) => {
                if let Some(builtin) = self.try_resolve_builtin_type(name) {
                    return builtin;
                }

                if let Some(declared) = self
                    .qualified_types
                    .get(&self.qualified_type_name(name, ns_str))
                {
                    return declared.clone();
                }

                let local_qualified = format!("{}/{}", ns_str, name);
                if let Some(alias_target) = self.qualified_variables.get(&local_qualified) {
                    return alias_target.clone();
                }

                self.try_resolve_namespaced_type(name)
                    .unwrap_or_else(|| TypeExpr::Named(name.clone()))
            }
            a::TypeExpr::Generic(name, params) => match (name.as_str(), params.as_slice()) {
                ("Vec", [inner]) => TypeExpr::Vec(Arc::new(
                    self.ast_type_to_type_expr_in_namespace(inner, ns_str),
                )),
                ("Map", [k, v]) => TypeExpr::Map(
                    Arc::new(self.ast_type_to_type_expr_in_namespace(k, ns_str)),
                    Arc::new(self.ast_type_to_type_expr_in_namespace(v, ns_str)),
                ),
                // `Fn<A, B, R>`, as `parse_type_annotation` reads it.
                (name, [params @ .., ret]) if Self::short_type_name(name) == "Fn" => {
                    TypeExpr::Function(
                        params
                            .iter()
                            .map(|param| self.ast_type_to_type_expr_in_namespace(param, ns_str))
                            .collect(),
                        Arc::new(self.ast_type_to_type_expr_in_namespace(ret, ns_str)),
                    )
                }
                _ => TypeExpr::Generic(
                    name.clone(),
                    params
                        .iter()
                        .map(|param| self.ast_type_to_type_expr_in_namespace(param, ns_str))
                        .collect(),
                ),
            },
            a::TypeExpr::Union(variants) => TypeExpr::Union(
                variants
                    .iter()
                    .map(|variant| self.ast_type_to_type_expr_in_namespace(variant, ns_str))
                    .collect(),
            ),
            a::TypeExpr::Optional(inner) => TypeExpr::Optional(Arc::new(
                self.ast_type_to_type_expr_in_namespace(inner, ns_str),
            )),
            _ => Self::ast_type_to_type_expr(expr),
        }
    }

    /// Normalize a type name to its short form (no namespace prefix). Used
    /// for user-facing diagnostic strings; the implementation registry is
    /// keyed by FQN — see [`Self::resolve_to_fqn`].
    fn short_type_name(name: &str) -> String {
        name.rsplit('/').next().unwrap_or(name).to_string()
    }

    /// Resolve a (possibly bare) type name to its fully-qualified form,
    /// preserving any `Enum.Variant` suffix. Resolution order:
    ///
    ///   1. **Already qualified** — names containing `/` are returned with
    ///      a namespace alias of `ns` resolved.
    ///   2. **Dotted variant** — `Enum.Variant` resolves `Enum` recursively
    ///      and re-attaches `.Variant`, so the registry can key
    ///      `Source -> ::myapp/Shape.Tri` consistently.
    ///   3. **Current namespace** — `format!("{}/{}", ns, name)` if the
    ///      type was declared in `ns`, or a var import there names it (then
    ///      the type it imports).
    ///   4. **Core types** — short names registered in `core_types` resolve
    ///      to the namespace where the `core: true` declaration lives.
    ///   5. **Built-in primitives** — `Str`, `Int`, etc. resolve to
    ///      `::hot::type/Foo`, matching the canonical names used in
    ///      `add_builtin_types`.
    ///   6. **Fallback** — the bare name. Keeps the registry keyed
    ///      consistently with the prior short-name behavior when a name
    ///      can't be resolved (test-only types, generic placeholders, etc.),
    ///      so we never silently drop a coercion arrow.
    ///
    /// `ns` is the namespace context to use for relative resolution — when
    /// resolving a payload type referenced inside a `TypeDef`, pass the
    /// type's `declaring_namespace`; when resolving a call-site argument,
    /// pass `self.context.current_namespace`.
    fn resolve_to_fqn(&self, name: &str, ns: &str) -> String {
        if name.is_empty() {
            return name.to_string();
        }
        if let Some((prefix, short)) = name.rsplit_once('/') {
            // `::alias/Shape.Tri` names `::target/Shape.Tri`.
            let prefix = self
                .namespace_aliases
                .get(ns)
                .and_then(|aliases| aliases.get(prefix))
                .or_else(|| {
                    (ns == self.context.current_namespace)
                        .then(|| self.context.resolve_alias(prefix))
                        .flatten()
                })
                .map_or(prefix, String::as_str);
            return format!("{prefix}/{short}");
        }
        if let Some((enum_part, variant)) = name.split_once('.') {
            let enum_fqn = self.resolve_to_fqn(enum_part, ns);
            return format!("{}.{}", enum_fqn, variant);
        }
        // The namespace's own type or var import, then a core type, as the
        // VM resolves a bare name.
        if !ns.is_empty() {
            let candidate = format!("{}/{}", ns, name);
            if self.qualified_types.contains_key(&candidate)
                || self.import_targets.contains_key(&candidate)
            {
                return self.qualified_type_name(name, ns);
            }
        }
        if let Some(fqn) = self.core_types.get(name) {
            return fqn.clone();
        }
        if Self::is_primitive_type_name(name) {
            return format!("::hot::type/{}", name);
        }
        // Fallback: keep the name as-is. This preserves correct lookups
        // for names the resolver can't fully qualify yet (e.g. generic
        // placeholders, types declared mid-file before they appear in
        // `qualified_types`) — both the writer and reader paths share
        // the same fallback so they still agree on the registry key.
        name.to_string()
    }

    /// FQN-resolve a `TypeExpr`'s short name in `ns`. Returns `None` for
    /// shapes (`Vec`/`Map`/`Function`) and `Any`-typed inputs that have no
    /// meaningful single-type identity to look up in the registry.
    fn type_expr_to_fqn(&self, expr: &TypeExpr, ns: &str) -> Option<String> {
        let short = Self::type_expr_short_name(expr)?;
        Some(self.resolve_to_fqn(&short, ns))
    }

    /// Record a `Source -> Target` coercion implementation in the registry,
    /// keyed by *fully-qualified* source/target names so two namespaces that
    /// happen to share a short name (e.g. each declares its own `Account`)
    /// register independent arrows. `ns_str` is the namespace the arrow
    /// was declared in — used to resolve bare type references via
    /// [`Self::resolve_to_fqn`].
    ///
    /// `src` is the AST source span of the new arrow, used for diagnostics
    /// when a duplicate is detected. When `is_top_level` is false (arrows
    /// declared inside function/lambda bodies), duplicates are silently
    /// merged - lexically-scoped local types in different functions can
    /// legitimately share short names like `Date -> Str` without that
    /// being an ambiguity at the use site.
    fn register_implementation(
        &mut self,
        source: &str,
        target: &str,
        src: Option<&Source>,
        ns_str: &str,
        is_top_level: bool,
    ) {
        let s = self.resolve_to_fqn(source, ns_str);
        let t = self.resolve_to_fqn(target, ns_str);
        let key = (s, t);

        let new_loc = src.map(|src| self.source_to_error_location(src));

        if let Some((enum_fqn, _)) = key.1.split_once('.') {
            self.arrows_into_enums
                .insert((key.0.clone(), enum_fqn.to_string()));
        }
        self.arrow_sources.insert(key.0.clone());
        self.arrow_targets.insert(key.1.clone());
        if !self.impl_registry.insert(key.clone()) {
            // Duplicate: arrow with this (source, target) short-name pair
            // was already registered. Build candidate strings citing both
            // declarations so the user can find them.
            let prev_loc = self.impl_locations.get(&key).and_then(|loc| loc.clone());

            // Idempotent re-registration: the type-checker pre-pass visits
            // the same top-level `Value::TypeImplementation` twice (once via
            // `register_top_level_value`, then again as `walk_values` re-
            // emits the root). If both registrations point at the same
            // source span, treat it as a no-op rather than a true duplicate.
            let same_position = match (&prev_loc, &new_loc) {
                (Some(a), Some(b)) => a.position == b.position,
                (None, None) => true,
                _ => false,
            };
            if same_position {
                return;
            }

            // Nested arrows can shadow local types and may be re-walked when
            // the same function body is processed multiple times; treat
            // duplicates as a silent no-op there.
            if !is_top_level {
                return;
            }

            let format_loc = |loc: &Option<ErrorLocation>| -> String {
                match loc {
                    Some(l) => match &l.file {
                        Some(f) => format!("{}:{}:{}", f.display(), l.line, l.column),
                        None => format!("line {}, column {}", l.line, l.column),
                    },
                    None => "<unknown location>".to_string(),
                }
            };

            let candidates = vec![
                format!("first declaration: {}", format_loc(&prev_loc)),
                format!("duplicate declaration: {}", format_loc(&new_loc)),
            ];

            // Display short names in diagnostics so users see the form
            // they wrote (`Triangle`) rather than the registry's FQN form
            // (`::myapp/Triangle`); the FQN keys still distinguish
            // collisions internally. Dotted-variant targets keep their
            // `Enum.Variant` shape — only the enum part is shortened.
            let target_short = match key.1.split_once('.') {
                Some((enum_part, variant)) => {
                    format!("{}.{}", Self::short_type_name(enum_part), variant)
                }
                None => Self::short_type_name(&key.1),
            };
            self.errors.add(CompilerError::AmbiguousTypeImplementation {
                source_type: Self::short_type_name(&key.0),
                target_type: target_short,
                candidates,
                location: new_loc,
            });
            return;
        }

        // First registration — remember its source for future diagnostics.
        self.impl_locations.insert(key.clone(), new_loc.clone());

        // If the target is a dotted variant (`Enum.Variant`), enroll the
        // variant in the enum's known-variant set. For open enums this is
        // the primary mechanism by which new variants become visible to
        // exhaustiveness checking and to `is-type` queries. For closed
        // enums we silently ignore — variants there are fixed at the
        // `enum { ... }` declaration.
        //
        // The enum part of the FQN target needs to come back to the short
        // name to look the type up in `context.types` (which is keyed by
        // short name).
        // The qualified entry is the target's own declaration; the short-name
        // entry merges every namespace's enum of that name, so one module's
        // open `Media` would let arrows extend another's closed one. A closed
        // enum takes no variant from an arrow; that is checked once every
        // namespace is registered, as the enum's may come after this one.
        if let Some((enum_fqn, variant_name)) = key.1.split_once('.') {
            self.variant_arrows.push((key.clone(), ns_str.to_string()));
            if self.context.types.get(enum_fqn).is_some_and(|td| {
                td.is_enum && !td.enum_is_open && !td.variants.contains(variant_name)
            }) {
                return;
            }
        }
        if let Some((enum_fqn, variant_name)) = key.1.split_once('.')
            && let Some(td) = self.context.types.get_mut(enum_fqn)
            && td.enum_is_open
        {
            td.variants.insert(variant_name.to_string());
            td.variant_payloads
                .entry(variant_name.to_string())
                .or_insert_with(|| key.0.clone());
        }
        if let Some((enum_fqn, variant_name)) = key.1.split_once('.')
            && let enum_short = Self::short_type_name(enum_fqn)
            && let Some(td) = self.context.types.get_mut(&enum_short)
            && td.enum_is_open
        {
            td.variants.insert(variant_name.to_string());
            // Record the source as the variant's payload type so that
            // auto-unwrap on dispatch (`coercion_available`) can flow a
            // value of `key.0` into a parameter typed as `enum_name`.
            td.variant_payloads
                .entry(variant_name.to_string())
                .or_insert_with(|| key.0.clone());
        }
    }

    /// Best-effort short name for a `TypeExpr`, used for implementation lookup.
    /// Returns `None` for shapes (Vec, Map, Function, Union, ...) where a
    /// coercion check doesn't apply.
    /// The name a type expression's declaration is known by, as it was
    /// resolved (qualified, or short); `None` for unnamed shapes.
    fn type_expr_name(expr: &TypeExpr) -> Option<&str> {
        match expr {
            TypeExpr::Named(name)
            | TypeExpr::Record {
                type_name: Some(name),
                ..
            } => Some(name),
            TypeExpr::Generic(name, _) if Self::names_result(expr) => Some(name),
            TypeExpr::Optional(inner) => Self::type_expr_name(inner),
            _ => None,
        }
    }

    fn type_expr_short_name(expr: &TypeExpr) -> Option<String> {
        let name = match expr {
            TypeExpr::Named(n) => n.as_str(),
            TypeExpr::Str => "Str",
            TypeExpr::Int => "Int",
            TypeExpr::Dec => "Dec",
            TypeExpr::Bool => "Bool",
            TypeExpr::Bytes => "Bytes",
            TypeExpr::Null => "Null",
            TypeExpr::Any => return None,
            TypeExpr::Optional(inner) => return Self::type_expr_short_name(inner),
            TypeExpr::Record {
                type_name: Some(name),
                ..
            } => name.as_str(),
            // What a conversion reads: the value it holds.
            TypeExpr::Newtype(_, inner) => return Self::type_expr_short_name(inner),
            _ => return None,
        };
        Some(Self::short_type_name(name))
    }

    /// Whether `name` refers to one of the language's primitive types.
    /// Primitive ↔ primitive coercions are always allowed (the runtime has
    /// dedicated implementations for every pair) so we don't require a
    /// registered implementation.
    ///
    /// **Use only on trusted strings** — i.e. names produced by the compiler
    /// itself, such as the suffix of a `::hot::type/X` qualified path. For
    /// names derived from a user-written `TypeExpr` (which may have been
    /// declared in a namespace, e.g. `::myapp/Str`), use
    /// [`Self::is_primitive_type_expr`] instead — `short_type_name` would
    /// strip the namespace and falsely match a user-declared type that shares
    /// a primitive's short name.
    fn is_primitive_type_name(name: &str) -> bool {
        matches!(
            name,
            "Str" | "Int" | "Dec" | "Bool" | "Bytes" | "Byte" | "Null" | "Any" | "Vec" | "Map"
        )
    }

    /// Whether `expr` is *structurally* one of the language's primitive
    /// types. This is the safe variant of [`Self::is_primitive_type_name`]
    /// for type-inference inputs: it inspects the `TypeExpr` variant
    /// directly, so a user-declared `::myapp/Str type { ... }` (which is a
    /// `TypeExpr::Named`, not `TypeExpr::Str`) does not get misidentified as
    /// the built-in primitive `Str`.
    ///
    /// `Optional<T>` is treated as primitive iff `T` is primitive, and so is
    /// a newtype, which converts as the value it holds. `Union` is
    /// intentionally **not** unwrapped — it can include user-declared
    /// variants, and the existing call sites that
    /// allow primitive-↔-primitive coercion already short-circuit before
    /// reaching them via `type_expr_short_name`.
    fn is_primitive_type_expr(expr: &TypeExpr) -> bool {
        match expr {
            TypeExpr::Str
            | TypeExpr::Int
            | TypeExpr::Dec
            | TypeExpr::Bool
            | TypeExpr::Bytes
            | TypeExpr::Byte
            | TypeExpr::Null
            | TypeExpr::Any
            | TypeExpr::Vec(_)
            | TypeExpr::Map(_, _) => true,
            TypeExpr::Optional(inner) | TypeExpr::Newtype(_, inner) => {
                Self::is_primitive_type_expr(inner)
            }
            _ => false,
        }
    }

    /// Last-resort implicit coercion check at function boundaries: returns
    /// true if there's a directly-registered `actual -> expected` arrow
    /// (no chaining, no transitive lookup). Used by overload resolution
    /// after the normal `types_are_compatible` check fails — letting
    /// `f(triangle)` find `f fn (s: Shape)` when `Triangle -> Shape.Tri`
    /// is in scope without forcing the caller to write `Shape.Tri(triangle)`
    /// explicitly.
    ///
    /// Only direct arrows are considered: implicit coercion intentionally
    /// doesn't follow chains like `A -> B` then `B -> C`. If `A -> C`
    /// isn't declared, the call site must be explicit.
    ///
    /// Also accepts the case where the source short name is a single
    /// arrow target into the expected enum, so `f(geom_tri)` (where
    /// `geom_tri: Geom.Tri`) can flow into `f fn (s: Geom)` without
    /// requiring an explicit `f(Geom(geom_tri))`.
    ///
    /// Lookups now run on FQN keys (see `register_implementation` and
    /// `resolve_to_fqn`), so two namespaces declaring distinct types with
    /// the same short name don't share registry entries. The short-name
    /// fallback inside `resolve_to_fqn` keeps unresolvable names looking
    /// up the same way for both writers and readers.
    ///
    /// New positive branches added here must still gate on
    /// [`Self::is_primitive_type_expr`] of the original `TypeExpr` rather
    /// than `is_primitive_type_name` of the short name — a user type that
    /// happens to share a primitive's short name should not silently
    /// coerce as if it were the built-in primitive.
    fn coercion_available(&self, actual: &TypeExpr, expected: &TypeExpr) -> bool {
        // An argument that may be null goes by what it is otherwise, and
        // a parameter that takes null by what else it takes.
        if let Some(held) = Self::without_null(actual) {
            return self.coercion_available(&held, expected);
        }
        if let Some(taken) = Self::without_null(expected) {
            return self.coercion_available(actual, &taken);
        }
        let newtype = |ty: &TypeExpr| match ty {
            TypeExpr::Newtype(name, _) => Some(name.to_string()),
            _ => None,
        };
        // Implicit coercion is intended for user-defined types (custom
        // structs, enum variant enrollment via `Source -> Enum.Variant`,
        // etc.). Primitive ↔ primitive arrows like `Str -> Int` exist in
        // `hot-std` purely to back the *explicit* constructor calls
        // (`Int(some_str)`); allowing them to fire implicitly at any
        // call site would silently turn `add("oops", 5)` into a parse
        // attempt and defeat the whole point of static typing.
        //
        // We therefore short-circuit when both sides are structurally
        // primitive. Coercions involving any user-declared type still
        // fall through to the registry lookup below, one declared over a
        // primitive (`Money type Dec`) by its own name.
        let (from, to) = (newtype(actual), newtype(expected));
        if from.is_none()
            && to.is_none()
            && Self::is_primitive_type_expr(actual)
            && Self::is_primitive_type_expr(expected)
        {
            return false;
        }

        let ns = self.context.current_namespace.as_str();
        let Some(src_fqn) = from.or_else(|| self.type_expr_to_fqn(actual, ns)) else {
            return false;
        };
        // Most types have no arrow, and a call tries every overload.
        if !self.arrow_sources.contains(&src_fqn) && !src_fqn.contains('.') {
            return false;
        }
        // Expected may be a dotted variant target like `Shape.Tri`; otherwise
        // resolve normally.
        let target_fqn = match expected {
            TypeExpr::Newtype(name, _) => name.to_string(),
            TypeExpr::Named(n) => self.resolve_to_fqn(n, ns),
            other => match self.type_expr_to_fqn(other, ns) {
                Some(s) => s,
                None => return false,
            },
        };
        if src_fqn == target_fqn {
            return false;
        }
        // Direct arrow lookup (covers both `Source -> Target` and dotted
        // variant targets like `Source -> Enum.Variant` since both are
        // stored under their resolved target FQN).
        if self.has_implementation(&src_fqn, &target_fqn) {
            return true;
        }
        // For variant-shaped enums, also accept `actual -> Enum` when the
        // target is `Enum.Variant` (so a value typed as the variant input
        // can flow into an enum-typed parameter without explicit wrapping).
        if let Some((enum_fqn, _variant)) = target_fqn.split_once('.')
            && self
                .impl_registry
                .contains(&(src_fqn.clone(), enum_fqn.to_string()))
        {
            return true;
        }
        // Variant-to-enum: if `src` is `Foo.Bar` and `expected` is `Foo`
        // (or any enum that already declares `Bar` as a variant), accept
        // the call. The runtime stores variants and enums in the same
        // tagged-map shape so no actual conversion is needed.
        if let Some((src_enum_fqn, src_variant)) = src_fqn.split_once('.')
            && src_enum_fqn == target_fqn
            && let Some(td) = self.named_type_definition(src_enum_fqn)
            && (td.enum_is_open || td.variants.contains(src_variant))
        {
            return true;
        }
        // Payload-to-enum: if `expected` is an enum and an arrow runs from
        // `src` into one of its variants (`Triangle -> Geom.Tri`), accept
        // the call: the runtime applies that arrow at the call boundary
        // (see `coerce_call_args` in `vm.rs`). Test coverage:
        // `hot/test/docs/coercion-implicit.hot::test-runtime-coerces-to-variant`.
        // A value of a variant's declared payload type with no such arrow
        // is not wrapped: no arm of the callee's `match` would take it.
        self.arrows_into_enums
            .contains(&(src_fqn, target_fqn.to_string()))
    }

    /// Whether an arrow runs from `source` to `target`. A variant takes its
    /// enum's arrows.
    fn has_implementation(&self, source: &str, target: &str) -> bool {
        let arrow = |from: &str| {
            self.impl_registry
                .contains(&(from.to_string(), target.to_string()))
        };
        arrow(source)
            || source
                .split_once('.')
                .is_some_and(|(enum_fqn, _)| arrow(enum_fqn))
    }

    /// Make `namespace` the one being checked, and return its path.
    fn enter_namespace(&mut self, namespace: &Namespace) -> String {
        let ns_path = namespace.path.to_string();
        // Reset the global scope so previous namespaces' top-level bindings
        // can't leak in via short-name lookup. Cross-namespace access still
        // works through `qualified_variables` and the core variable registry.
        self.context.enter_namespace(ns_path.clone());

        // Snapshot namespace aliases declared at the top of this namespace so we can
        // resolve qualified function calls written via the alias form (e.g. `::ctx/get`
        // when `::ctx ::hot::ctx` was declared).
        let mut alias_map: AHashMap<String, String> = AHashMap::new();
        for (alias, target) in &namespace.aliases {
            alias_map.insert(alias.to_string(), target.to_string());
        }
        self.context.set_current_aliases(alias_map);
        ns_path
    }

    /// Register the signatures of every namespace before any body is
    /// checked. A call is checked against the signatures registered so far,
    /// so a call into a namespace checked later found none and passed
    /// unchecked, while the same call the other way round was reported.
    ///
    /// Whatever these parses report, `check_namespace` reports again when it
    /// registers its own namespace's signatures: they are dropped here.
    fn register_all_function_signatures(&mut self, program: &Program) {
        let errors = self.errors.errors.len();
        let warnings = self.errors.warnings.len();
        for namespace in program.namespaces.values() {
            let ns_path = self.enter_namespace(namespace);
            self.register_function_signatures(namespace, &ns_path);
        }
        self.errors.errors.truncate(errors);
        self.errors.warnings.truncate(warnings);
    }

    /// Collect `namespace`'s function signatures, for all arities.
    fn register_function_signatures(&mut self, namespace: &Namespace, ns_path: &str) {
        // A function may be defined in two ways that both produce multiple arities:
        //   1. Comma-joined arities in a single `fn` form → Value::Fn(Vec<FnDef>).
        //   2. Repeated top-level `name fn (...) { ... }` declarations → the parser
        //      collapses these into a Value::MultipleValues containing several
        //      Value::Fn entries (interleaved with self-Var refs).
        // Both shapes need to be merged so arity dispatch works.
        // Aggregate signatures by qualified name first. The parser may emit the
        // same logical function as several distinct `Var` entries (different
        // `src` positions hash differently in `IndexMap<Var, Value>`), so a
        // single qualified name can map to multiple `(var, value)` pairs that
        // each contribute one or more arities. We collect them all before
        // registering so later entries don't clobber earlier ones.
        let mut sigs_by_name: ahash::AHashMap<String, Vec<FunctionSignature>> =
            ahash::AHashMap::new();
        let mut lazy_masks = LazyMasks::new();

        for (var, value) in &namespace.scope.vars {
            let var_name = var.sym.name().to_string();
            let qualified_name = format!("{}/{}", ns_path, var_name);

            let mut all_fn_defs: Vec<&crate::lang::ast::FnDef> = Vec::new();
            collect_fn_defs(value, &mut all_fn_defs);

            if all_fn_defs.is_empty() {
                continue;
            }

            self.check_mixed_lazy_overloads(var, &all_fn_defs, &mut lazy_masks);
            let entry = sigs_by_name.entry(qualified_name).or_default();
            for fn_def in all_fn_defs {
                let mut parameter_types = Vec::new();
                let aliased: Vec<Option<ParamAlias>> = fn_def
                    .args
                    .args
                    .iter()
                    .map(|arg| self.param_alias(arg.type_annotation.as_deref()?, ns_path))
                    .collect();
                for arg in &fn_def.args.args {
                    if let Some(type_annotation) = &arg.type_annotation {
                        parameter_types.push(self.parse_type_annotation(
                            type_annotation,
                            arg.var.src.as_ref().or(var.src.as_ref()),
                        ));
                    } else {
                        parameter_types.push(TypeExpr::Any);
                    }
                }

                // hot-std's declarations name what a call gives when it
                // returns, and some never do: `fail` declares `Failure`.
                let nominal_return = fn_def
                    .return_type
                    .as_deref()
                    .filter(|_| !crate::lang::runtime::native_core::is_hot_std_namespace(ns_path))
                    .map(|annotation| self.parse_type_annotation_in(annotation, ns_path))
                    .filter(|declared| self.is_nominal_type(declared));
                entry.push(FunctionSignature {
                    return_type: TypeExpr::Any,
                    parameter_types,
                    variadic: fn_def.args.variadic,
                    nominal_return,
                    aliased,
                });
            }
        }

        for (qualified_name, signatures) in sigs_by_name {
            self.context
                .replace_function_signatures(qualified_name, signatures);
        }
    }

    /// How an annotation written in `namespace` names a refinement, a
    /// literal union or a newtype, or spells a literal: what it resolves to
    /// doesn't say which overload the VM prefers.
    fn param_alias(&self, annotation: &str, namespace: &str) -> Option<ParamAlias> {
        fn is_literals(ty: &TypeExpr) -> bool {
            match ty {
                TypeExpr::Literal(_) => true,
                TypeExpr::Union(members) => members.iter().all(is_literals),
                _ => false,
            }
        }
        let mut names_literals = annotation.contains('"');
        let mut names_other = false;
        for name in annotation.split(|c: char| !(c.is_alphanumeric() || "_-$/:.".contains(c))) {
            if name.starts_with(|c: char| c.is_ascii_digit() || c == '-') {
                names_literals = true;
                continue;
            }
            let last = name.rsplit('/').next().unwrap_or(name);
            if name.is_empty()
                || last.contains('.')
                || self.try_resolve_builtin_type(name).is_some()
            {
                continue;
            }
            let qualified = self.qualified_type_name(name, namespace);
            match self.qualified_types.get(&qualified) {
                Some(declared) if is_literals(declared) => names_literals = true,
                Some(TypeExpr::Named(own)) if *own == qualified => {}
                Some(_) => names_other = true,
                None => {}
            }
        }
        (names_literals || names_other).then(|| ParamAlias {
            annotation: annotation.to_string(),
            literals_only: !names_other,
        })
    }

    /// Whether `annotation`, written in the current namespace, names a type
    /// that a `where` refines.
    fn names_refinement(&self, annotation: &str) -> bool {
        !self.refinements.is_empty()
            && annotation
                .split(|c: char| !(c.is_alphanumeric() || "_-$/:.".contains(c)))
                .filter(|name| !name.is_empty())
                .any(|name| {
                    let qualified = self.qualified_type_name(name, &self.context.current_namespace);
                    self.refinements.contains(&qualified)
                })
    }

    /// `mixed-lazy-overloads`: overloads taking the same number of
    /// arguments that defer different parameters. The call site evaluates
    /// its arguments for the overload it binds, and the VM only switches to
    /// a sibling deferring the same parameters, so the other overload never
    /// runs for that call, whatever the argument types.
    fn check_mixed_lazy_overloads<'a>(
        &mut self,
        var: &'a Var,
        fn_defs: &[&crate::lang::ast::FnDef],
        lazy_masks: &mut LazyMasks<'a>,
    ) {
        let name = var.sym.name();
        for fn_def in fn_defs {
            let mask: Vec<bool> = fn_def.args.args.iter().map(|a| a.lazy).collect();
            let key = (name, mask.len(), fn_def.args.variadic);
            let seen = lazy_masks.entry(key).or_default();
            let differs = seen.first().is_some_and(|first| *first != mask);
            if !seen.contains(&mask) {
                seen.push(mask);
            }
            if !differs {
                continue;
            }
            let location = fn_def
                .args
                .args
                .first()
                .and_then(|a| a.var.src.as_ref())
                .or(var.src.as_ref())
                .map(|s| self.source_to_error_location(s));
            if self.warned_at("mixed-lazy-overloads", &location) {
                continue;
            }
            let count = fn_def.args.args.len();
            self.errors.add_warning(CompilerError::Constraint {
                code: "mixed-lazy-overloads",
                message: format!(
                    "overloads of `{name}` taking {count} argument{} differ in which parameters \
                     are `lazy`, so a call can't switch between them by argument type",
                    if count == 1 { "" } else { "s" }
                ),
                help: Some(
                    "mark the same parameters `lazy` in every overload of one arity, or give \
                     the overloads different names"
                        .to_string(),
                ),
                warning: true,
                location,
            });
        }
    }

    fn check_namespace(&mut self, namespace: &Namespace) -> CompilerResult<()> {
        let ns_path = self.enter_namespace(namespace);
        self.register_function_signatures(namespace, &ns_path);

        // Where each name is first bound. Only values count: a function or
        // a type is bound before any top-level expression runs.
        let mut first_bound: AHashMap<String, usize> = AHashMap::new();
        // Repeated declarations of one function are one `MultipleValues`.
        let is_definition = |value: &Value| {
            let defines = |v: &Value| {
                matches!(
                    v,
                    Value::Fn(_) | Value::TypeDef(_) | Value::TypeImplementation(_)
                )
            };
            match value {
                Value::MultipleValues(values) => values.iter().any(defines),
                other => defines(other),
            }
        };
        for (index, (var, value)) in namespace.scope.vars.iter().enumerate() {
            if !is_definition(value) && var.deep_set.is_none() && var.deep_path.is_none() {
                first_bound
                    .entry(var.sym.name().to_string())
                    .or_insert(index);
            }
        }
        // A name bound as a function or a type anywhere isn't a forward
        // reference to a value.
        for (var, value) in &namespace.scope.vars {
            if is_definition(value) {
                first_bound.remove(var.sym.name());
            }
        }
        self.top_level_position = Some((0, first_bound));

        // Infer types for all variables
        for (index, (var, value)) in namespace.scope.vars.iter().enumerate() {
            if let Some((position, _)) = self.top_level_position.as_mut() {
                *position = index;
            }
            let var_name = var.sym.name().to_string();

            // Track the qualified name of the definition whose body we're about
            // to walk so the deprecation check can suppress self-references.
            self.current_def = Some(format!("{}/{}", ns_path, var_name));
            self.current_def_src = var.src.clone();
            // Names bound inside the value (`r { inc (s) {...} inc("a") }`)
            // are locals of it, and shadow functions as the compiler does.
            self.context.push_scope();
            let inferred_type = self.infer_value_type(value);
            // A statement: the parser names it (`$var_1`), nothing reads it.
            if var_name.starts_with("$var_") {
                self.warn_function_never_called(value, None);
            }
            self.context.pop_scope_keeping_values();
            let inferred_type = if let Some(annotation) = &var.type_annotation {
                let constraint = self.parse_type_annotation(annotation, var.src.as_ref());
                // A user function call infers as `Any`: check the type its
                // callee declares it returns.
                let returned = self.untyped_binding_type(value, inferred_type.clone());
                self.warn_annotation_mismatch(
                    &var_name,
                    annotation,
                    &constraint,
                    &returned,
                    Some(value),
                    var.src.as_ref(),
                );
                self.check_variant_result(
                    "bound as",
                    &constraint,
                    &inferred_type,
                    var.src.as_ref(),
                );
                self.apply_annotation_constraint(inferred_type, &constraint)
            } else {
                self.untyped_binding_type(value, inferred_type)
            };
            self.current_def = None;
            self.current_def_src = None;
            // A deep-path assignment (`ports[3] 5`, `m.b 2`) mutates the
            // existing binding; the assigned value's type must not replace
            // the root's recorded type (Vec -> Int would fail later
            // collection calls with a spurious mismatch). The value was
            // still walked above so errors inside it are reported.
            if var.deep_set.is_none() && var.deep_path.is_none() {
                self.context.add_variable(var_name, inferred_type);
            } else if let Some(path) = var.deep_set.as_ref().or(var.deep_path.as_ref())
                && let Some(root) = self.context.get_variable_type(&var_name).cloned()
            {
                // `cfg.port 8080` binds `cfg` again, with the path set.
                let updated = Self::deep_set_type(&root, path, inferred_type);
                self.context.add_variable(var_name, updated);
            }
        }
        self.top_level_position = None;

        Ok(())
    }

    /// The type of a value after a deep-path assignment sets `path` in it
    /// to a value of type `value`: `{port: Str}` with `.port` set to an Int
    /// is `{port: Int}`. A path into a value whose shape isn't known leaves
    /// its type as it was.
    fn deep_set_type(
        base: &TypeExpr,
        path: &crate::lang::ast::DeepPath,
        value: TypeExpr,
    ) -> TypeExpr {
        use crate::lang::ast::DeepPath;
        let (key, rest) = match path {
            DeepPath::Key(key) => (Some(key), None),
            DeepPath::Chain(head, tail) => match &**head {
                DeepPath::Key(key) => (Some(key), Some(&**tail)),
                _ => (None, Some(&**tail)),
            },
            _ => (None, None),
        };
        match base {
            TypeExpr::Record {
                fields,
                open,
                type_name,
                nominal,
            } if key.is_some() => {
                let key = key.expect("checked above");
                let mut fields = (**fields).clone();
                let field_value = match rest {
                    None => value,
                    Some(rest) => {
                        let inner = fields.get(key).cloned().unwrap_or(TypeExpr::Record {
                            fields: Arc::default(),
                            open: false,
                            type_name: None,
                            nominal: false,
                        });
                        Self::deep_set_type(&inner, rest, value)
                    }
                };
                fields.insert(key.clone(), field_value);
                TypeExpr::Record {
                    fields: Arc::new(fields),
                    open: *open,
                    type_name: type_name.clone(),
                    nominal: *nominal,
                }
            }
            // An index or an append into a Vec adds an element type.
            TypeExpr::Vec(element) if key.is_none() && rest.is_none() => {
                TypeExpr::Vec(Arc::new(Self::union_of([(**element).clone(), value])))
            }
            _ => base.clone(),
        }
    }

    /// Infer the type of a Value
    fn infer_value_type(&mut self, value: &Value) -> TypeExpr {
        match value {
            Value::Val(val, type_info) => {
                self.check_literal_expressions(val);
                if let Some(ann) = type_info {
                    // A literal's own tag says less than its entries do.
                    if (ann == "Map" && matches!(val, Val::Map(_)))
                        || (ann == "Vec" && matches!(val, Val::Vec(_)))
                    {
                        return self.infer_val_type(val);
                    }
                    self.parse_type_annotation(ann, None)
                } else {
                    self.infer_val_type(val)
                }
            }

            Value::Ref(hot_ref) => match hot_ref {
                Ref::Var(var_ref) => {
                    self.check_variant_reference(value);
                    if matches!(
                        var_ref.var.deep_path,
                        Some(crate::lang::ast::DeepPath::Key(_))
                    ) && let Some(variant) = self.variant_value_type(value)
                    {
                        return variant;
                    }
                    let var_name = &var_ref.var.sym.name();
                    self.check_top_level_order(var_name, var_ref);
                    let base = self
                        .context
                        .get_variable_type(var_name)
                        .cloned()
                        // Fall back to the core variable registry so
                        // auto-imported core symbols (declared with
                        // `meta {core: true}` in another namespace) resolve to
                        // their qualified type instead of `Any`. If multiple
                        // namespaces declare the same core name, take the
                        // last registered match: the runtime core registry
                        // keeps the last registration, so a project's core
                        // `Next` enum overrides hot-std's core `Next` struct.
                        .or_else(|| {
                            self.core_variables
                                .get(*var_name)
                                .and_then(|qualifieds| qualifieds.last())
                                .and_then(|qualified| {
                                    self.qualified_variables.get(qualified).cloned()
                                })
                        })
                        .unwrap_or(TypeExpr::Any);
                    if let Some(path) = &var_ref.var.deep_path {
                        let location = var_ref
                            .src
                            .as_ref()
                            .or(var_ref.var.src.as_ref())
                            .map(|s| self.source_to_error_location(s));
                        self.resolve_deep_path_type(&base, path, location.as_ref())
                    } else {
                        if let TypeExpr::Named(name) = &base
                            && name.contains('.')
                            && let Some(src) = var_ref.src.as_ref().or(var_ref.var.src.as_ref())
                        {
                            self.variant_reads.insert(name.clone(), src.clone());
                        }
                        base
                    }
                }
                Ref::Ns(ns_ref) => {
                    self.check_variant_reference(value);
                    if let Some(variant) = self.variant_value_type(value) {
                        return variant;
                    }
                    // Resolve `::alias/name` against the current namespace
                    // alias map, then look up the qualified variable type
                    // populated during `collect_qualified_variables`.
                    let base = self
                        .lookup_qualified_ns_ref(ns_ref, self.context.current_aliases_ref())
                        .unwrap_or(TypeExpr::Any);
                    let Some(qualified) =
                        Self::qualified_ns_ref_name(ns_ref, self.context.current_aliases_ref())
                    else {
                        return base;
                    };
                    let Some((namespace, member)) = qualified.rsplit_once('/') else {
                        return base;
                    };
                    match member.split_once('.') {
                        // `::ns/cfg.port`: a path read off a namespace's var.
                        Some((root, path)) if !root.is_empty() => self
                            .ns_ref_path_type(
                                &format!("{namespace}/{root}"),
                                path,
                                ns_ref.src.as_ref(),
                            )
                            .unwrap_or(base),
                        _ => base,
                    }
                }
            },

            Value::FnCall(fn_call) => {
                let piped = usize::from(self.in_pipe_flow);
                let call_type = self.infer_function_call_type(fn_call);
                let Some(path) = &fn_call.result_path else {
                    return call_type;
                };
                // A path read off the result (`f(x).field`) is checked as
                // one read through a typed binding is. User function calls
                // infer as `Any`, so take the type the callee declares it
                // returns.
                let base = match call_type {
                    TypeExpr::Any => self
                        .declared_return_type(fn_call, piped)
                        .unwrap_or(TypeExpr::Any),
                    call_type => call_type,
                };
                let location = fn_call
                    .src
                    .as_ref()
                    .map(|s| self.source_to_error_location(s));
                self.resolve_deep_path_type(&base, path, location.as_ref())
            }

            Value::Flow(flow) => self.infer_flow_type(flow),

            Value::Fn(fn_defs) => {
                // Function definitions - infer function type from signature
                self.infer_function_definition_type(fn_defs)
            }

            Value::TemplateLiteral(template) => {
                // Check each `${...}` the way a call argument is checked,
                // so a wrong-arity call inside a template is reported.
                for part in &template.parts {
                    if let crate::lang::ast::TemplatePart::Expression(expr) = part {
                        let part_type = self.infer_argument_type(expr);
                        self.check_variant_in_template(&part_type);
                    }
                }
                TypeExpr::Str
            }

            Value::TypeDef(type_def) => {
                // Process type definition and validate generic parameters
                self.process_type_definition(type_def)
            }

            Value::TypeImplementation(type_impl) => {
                // Process type implementation and validate it
                self.process_type_implementation(type_impl)
            }

            Value::Lambda(lambda) => {
                // Walk the lambda body for type-checking side effects, with the
                // lambda's parameters bound in a fresh lexical scope.
                let mut parameter_types = Vec::new();
                self.context.push_scope();
                for arg in &lambda.args.args {
                    let param_type = if let Some(ann) = &arg.type_annotation {
                        self.parse_type_annotation(ann, None)
                    } else {
                        TypeExpr::Any
                    };
                    parameter_types.push(param_type.clone());
                    let name = arg.var.sym.name().to_string();
                    let param_type = Self::bound_parameter_type(&lambda.args, arg, param_type);
                    self.context.add_parameter(name, param_type);
                }

                self.in_fn_body += 1;
                let saved_pipe = self.in_pipe_flow;
                self.in_pipe_flow = false;
                let body_type = self.infer_value_type(&lambda.body);
                // A declared return type gets the same definite-mismatch
                // warning a named function's does.
                if let Some(ret_ann) = &lambda.return_type {
                    let constraint = self.parse_type_annotation_quiet(ret_ann);
                    let src = lambda
                        .args
                        .args
                        .first()
                        .and_then(|a| a.var.src.clone())
                        .or_else(|| self.current_def_src.clone());
                    self.warn_annotation_mismatch(
                        "anonymous function",
                        ret_ann,
                        &constraint,
                        &body_type,
                        None,
                        src.as_ref(),
                    );
                }
                self.in_pipe_flow = saved_pipe;
                self.in_fn_body -= 1;

                self.context.pop_scope();

                TypeExpr::Function(parameter_types.into(), Arc::new(TypeExpr::Any))
            }

            Value::Cond(_label, predicate, body) => {
                // A cond branch: walk both predicate and body for side-effect checks.
                let _ = self.infer_value_type(predicate);
                let mut narrowed = Vec::new();
                self.narrow(predicate, true, &mut narrowed);
                // A branch's body is a scope of its own at run time.
                self.context.push_scope();
                let body_type = self.infer_flow_type(body);
                self.context.pop_scope();
                self.widen(narrowed);
                body_type
            }

            Value::CondDefault(body) => {
                self.context.push_scope();
                let body_type = self.infer_flow_type(body);
                self.context.pop_scope();
                body_type
            }

            Value::Match(match_expr) => {
                let mut subject_type = self.infer_value_type(&match_expr.value);
                // User function calls infer as `Any`; take the type the
                // callee declares it returns. Arms naming `Result` match
                // the call's Result, which `check_match_exhaustiveness_for`
                // allows for.
                if matches!(subject_type, TypeExpr::Any)
                    && let Some(declared) = self.declared_call_return_type(&match_expr.value)
                {
                    subject_type = declared;
                }
                let subject_name = match &*match_expr.value {
                    Value::Ref(Ref::Var(var_ref))
                        if var_ref.var.deep_path.is_none() && var_ref.var.deep_set.is_none() =>
                    {
                        Some(var_ref.var.sym.name().to_string())
                    }
                    _ => None,
                };
                self.check_arm_variants(match_expr.arms.iter());
                // Walk each arm once; a nested match walked again per
                // level would cost exponential time in the nesting depth.
                let arm_refs: Vec<&MatchArm> = match_expr.arms.iter().collect();
                let held = self.arm_subject_types(
                    subject_name.as_deref(),
                    &arm_refs,
                    !match_expr.match_all,
                );
                let arm_types: Vec<TypeExpr> = arm_refs
                    .iter()
                    .zip(held)
                    .map(|(arm, held)| {
                        self.infer_match_arm_body(arm, subject_name.as_deref(), held)
                    })
                    .collect();
                let errors_before = self.errors.errors.len();
                if !self.is_ok_call(&match_expr.value) {
                    self.warn_err_skips_default(&subject_type, &arm_refs);
                }
                if !match_expr.match_all {
                    let location = match_expr
                        .src
                        .as_ref()
                        .map(|s| self.source_to_error_location(s));
                    subject_type = self.consumed_subject(&subject_type, &arm_refs);
                    self.check_match_exhaustiveness_for(&subject_type, &arm_refs, location);
                    self.warn_dead_arms(&arm_refs);
                    self.warn_impossible_arms(&subject_type, &arm_refs);
                }
                let exhaustive = self.errors.errors.len() == errors_before
                    && self.match_takes_every_value(&subject_type, &arm_refs);
                if match_expr.match_all {
                    self.flow_result_type(
                        match_expr.result_modifier.as_ref(),
                        arm_types,
                        None,
                        true,
                        false,
                    )
                } else if match_expr.result_modifier.is_some() {
                    self.flow_result_type(
                        match_expr.result_modifier.as_ref(),
                        arm_types,
                        None,
                        false,
                        false,
                    )
                } else {
                    // The match yields any arm's value, and null when no arm
                    // matches.
                    let mut arm_types = arm_types;
                    if !exhaustive {
                        arm_types.push(TypeExpr::Null);
                    }
                    if arm_types.iter().any(|t| matches!(t, TypeExpr::Any)) {
                        TypeExpr::Any
                    } else {
                        Self::union_with_null(arm_types)
                    }
                }
            }

            Value::MultipleValues(values) => {
                // `MultipleValues` covers two distinct cases:
                //   (a) Local variable assignment inside a function body, where
                //       the parser emits `[Value::Ref(Var{name,..}), expr]`.
                //       Without binding `name → infer(expr)`, every later
                //       reference to the local would resolve to `Any` and we'd
                //       miss type errors on the other side of the assignment.
                //   (b) Multi-arity declarations / repeated top-level
                //       assignments — just walk each value for side-effects.
                if values.len() == 2
                    && let Value::Ref(Ref::Var(var_ref)) = &values[0]
                    && var_ref.var.deep_path.is_none()
                    && var_ref.var.deep_set.is_none()
                {
                    if matches!(values[1], Value::Fn(_)) {
                        // The function's body can call it by name.
                        self.context
                            .add_variable(var_ref.var.sym.name().to_string(), TypeExpr::Any);
                        self.nested_fn_name = Some((
                            var_ref.var.sym.name().to_string(),
                            var_ref.src.clone().or_else(|| var_ref.var.src.clone()),
                        ));
                    }
                    let inferred = self.infer_value_type(&values[1]);
                    self.nested_fn_name = None;
                    let assigned = if let Some(ann) = var_ref.var.type_annotation.as_ref() {
                        let constraint = self.parse_type_annotation(ann, None);
                        let returned = self.untyped_binding_type(&values[1], inferred.clone());
                        self.warn_annotation_mismatch(
                            var_ref.var.sym.name(),
                            ann,
                            &constraint,
                            &returned,
                            Some(&values[1]),
                            var_ref.src.as_ref().or(var_ref.var.src.as_ref()),
                        );
                        self.check_variant_result(
                            "bound as",
                            &constraint,
                            &inferred,
                            var_ref.src.as_ref().or(var_ref.var.src.as_ref()),
                        );
                        self.apply_annotation_constraint(inferred, &constraint)
                    } else {
                        self.untyped_binding_type(&values[1], inferred)
                    };
                    let name = var_ref.var.sym.name().to_string();
                    self.bind_local(name, &values[1], assigned.clone());
                    assigned
                } else {
                    let mut last_type = TypeExpr::Any;
                    for v in values {
                        last_type = self.infer_value_type(v);
                    }
                    // Arities declared one by one make a plain `Fn`.
                    let arities: usize = values
                        .iter()
                        .map(|v| match v {
                            Value::Fn(defs) => defs.len(),
                            _ => 0,
                        })
                        .sum();
                    if arities > 1 {
                        return self.parse_type_annotation_quiet("Fn");
                    }
                    last_type
                }
            }

            Value::MapWithSpread {
                base_entries,
                spread_entries,
            } => {
                for entry in base_entries.values() {
                    self.check_literal_expressions(entry);
                }
                for (_, spread) in spread_entries {
                    self.infer_value_type(spread);
                }
                TypeExpr::Map(Arc::new(TypeExpr::Any), Arc::new(TypeExpr::Any))
            }
            // `do expr` and a raw value are the expression's value.
            Value::Do(inner) | Value::Raw(inner) => match self.infer_value_type(inner) {
                TypeExpr::Lazy(inner_type) => Arc::unwrap_or_clone(inner_type),
                other => other,
            },
            // `...expr` in a Vec literal: the expression is checked, and
            // what it spreads is not one value.
            Value::Spread(inner) => {
                let _ = self.infer_value_type(inner);
                TypeExpr::Any
            }
            // Other value types default to Any for now
            _ => TypeExpr::Any,
        }
    }

    /// `use-before-definition`: a top-level expression reading a value
    /// its namespace binds only later (`y add(x, 1)` then `x 5`). Top-level
    /// bindings run in order, so the read fails at run time. Function
    /// bodies run later, when every binding is made.
    fn check_top_level_order(&mut self, name: &str, var_ref: &crate::lang::ast::VarRef) {
        if self.in_fn_body > 0 {
            return;
        }
        let Some((position, first_bound)) = &self.top_level_position else {
            return;
        };
        let Some(&bound_at) = first_bound.get(name) else {
            return;
        };
        if bound_at < *position
            || self.context.get_variable_type(name).is_some()
            || self.core_variables.contains_key(name)
        {
            return;
        }
        let location = var_ref
            .src
            .as_ref()
            .or(var_ref.var.src.as_ref())
            .map(|s| self.source_to_error_location(s));
        if self.errors.errors.iter().any(|e| {
            matches!(e, CompilerError::Constraint { code: "use-before-definition", location: l, .. } if *l == location)
        }) {
            return;
        }
        self.errors.errors.push(CompilerError::Constraint {
            code: "use-before-definition",
            message: format!(
                "`{name}` is read here, before the binding that makes it runs: top-level \
                 bindings run in order"
            ),
            help: Some(format!(
                "bind `{name}` before this line, or read it in a function"
            )),
            warning: false,
            location,
        });
    }

    /// The type of a type's name used as a value (`map-vals(m, Str)`,
    /// `apply(Draft, ...)`): its constructor, a function returning the type.
    /// A value *of* the type has the type itself. `name` is the name as
    /// written and `base` the type its binding has: the type declaration
    /// binds the type's own name to `Named(type)`.
    fn constructor_reference_type(&self, name: &str, base: &TypeExpr) -> Option<TypeExpr> {
        let TypeExpr::Named(type_name) = base else {
            return None;
        };
        let short = Self::short_type_name(type_name);
        if short != name || !name.starts_with(char::is_uppercase) || type_name.contains('.') {
            return None;
        }
        let declared = self.named_type_definition(type_name).is_some()
            || self.qualified_types.contains_key(type_name)
            || self.try_resolve_local_type(name).is_some()
            || self.try_resolve_core_type(name).is_some();
        if !declared {
            return None;
        }
        // Constructors of its own may take any number of values, which a
        // plain `Fn` says.
        let qualified = self
            .declared_type_fqn(name)
            .unwrap_or_else(|| type_name.clone());
        if self.custom_constructors.contains(&qualified)
            || self.context.functions.contains_key(&qualified)
        {
            return Some(TypeExpr::Named("::hot::type/Fn".to_string()));
        }
        // An enum is built by its variants, not by its name.
        if self.is_enum_without_constructors(&qualified) {
            return None;
        }
        // A type declared over another builds a value of that one.
        let built = type_name
            .strip_prefix("::hot::type/")
            .and_then(|short| self.try_resolve_builtin_type(short))
            .or_else(|| self.qualified_types.get(&qualified).cloned())
            .unwrap_or_else(|| base.clone());
        Some(TypeExpr::Function([TypeExpr::Any].into(), Arc::new(built)))
    }

    /// Whether `qualified` is an enum that nothing builds by its own name:
    /// no constructor of its own, and no function named after it.
    fn is_enum_without_constructors(&self, qualified: &str) -> bool {
        self.context
            .types
            .get(qualified)
            .is_some_and(|td| td.is_enum && !td.is_struct && !td.is_literal_union)
            && !qualified.starts_with("::hot::type/")
            && !self.custom_constructors.contains(qualified)
            && !self.context.functions.contains_key(qualified)
    }

    /// The type of a path read off another namespace's var
    /// (`::b/cfg.port`): the var's type, walked down the path, with an
    /// `unknown-field` warning for a field a known record lacks. `None`
    /// when `root` names no var, or the path isn't a plain field path:
    /// `::ns/Enum.Variant` names a variant.
    fn ns_ref_path_type(
        &mut self,
        root: &str,
        path: &str,
        src: Option<&Source>,
    ) -> Option<TypeExpr> {
        let mut current = self.qualified_variables.get(root)?.clone();
        if matches!(current, TypeExpr::Named(_)) && self.qualified_types.contains_key(root) {
            return None;
        }
        let location = src.map(|s| self.source_to_error_location(s));
        for key in path.split('.') {
            if key.is_empty()
                || !key
                    .chars()
                    .all(|c| c.is_alphanumeric() || c == '-' || c == '_')
            {
                return None;
            }
            current = self.value_type(&current, key, location.as_ref());
        }
        Some(current)
    }

    /// Check the expressions a literal holds. A Map or Vec literal keeps
    /// each entry that isn't itself a literal as a boxed expression, at any
    /// depth, and the literal's own type is inferred without looking inside
    /// them: a call written in a literal (`{total: sum(a, b, c)}`) went
    /// unchecked, as did a `match` there. Their types still don't feed the
    /// literal's.
    fn check_literal_expressions(&mut self, val: &Val) {
        match val {
            Val::Box(boxed) => {
                if let Some(node) = boxed.as_any().downcast_ref::<crate::lang::ast::AstNode>() {
                    self.infer_value_type(&node.0);
                } else if let Some(call) = boxed.as_any().downcast_ref::<crate::lang::ast::FnCall>()
                {
                    self.infer_value_type(&Value::FnCall(call.clone()));
                }
            }
            Val::Map(entries) => {
                for entry in entries.values() {
                    self.check_literal_expressions(entry);
                }
            }
            Val::Vec(elements) => {
                for element in elements.iter() {
                    self.check_literal_expressions(element);
                }
            }
            _ => {}
        }
    }

    /// Infer the type of a Val
    #[allow(clippy::only_used_in_recursion)]
    fn infer_val_type(&self, val: &Val) -> TypeExpr {
        match val {
            Val::Null => TypeExpr::Null,
            Val::Bool(_) => TypeExpr::Bool,
            Val::Int(_) => TypeExpr::Int,
            Val::Dec(_) => TypeExpr::Dec,
            Val::Str(_) => TypeExpr::Str,
            Val::Byte(_) => TypeExpr::Byte,
            Val::Bytes(_) => TypeExpr::Bytes,
            // Every element counts: `[1, "a"]` is a `Vec<Int | Str>`.
            Val::Vec(elements) => TypeExpr::Vec(Arc::new(Self::union_of(
                elements.iter().map(|element| self.infer_val_type(element)),
            ))),
            Val::Map(_) => self.infer_record_type(val),
            Val::Box(_) => TypeExpr::Any, // Boxed values are dynamic
        }
    }

    fn infer_record_type(&self, val: &Val) -> TypeExpr {
        let Val::Map(map) = val else {
            return TypeExpr::Map(Arc::new(TypeExpr::Any), Arc::new(TypeExpr::Any));
        };

        let mut fields = AHashMap::new();
        for (key, value) in map.iter() {
            let Val::Str(field_name) = key else {
                return TypeExpr::Map(Arc::new(TypeExpr::Any), Arc::new(TypeExpr::Any));
            };
            fields.insert(field_name.to_string(), self.infer_val_type(value));
        }

        TypeExpr::Record {
            fields: Arc::new(fields),
            open: false,
            type_name: None,
            nominal: false,
        }
    }

    /// True when a type is definite enough to participate in the
    /// annotation-mismatch warning: a concrete primitive, literal, or
    /// container, a declared struct, enum or variant (a literal union is
    /// already its members), and a union of definite members. `Any`,
    /// unresolved `Named` types, functions, and other inference-weak shapes
    /// never participate, so the check stays quiet at the cost of missing
    /// some mismatches.
    fn type_is_definite(&self, t: &TypeExpr) -> bool {
        match t {
            TypeExpr::Null
            | TypeExpr::Bool
            | TypeExpr::Int
            | TypeExpr::Dec
            | TypeExpr::Str
            | TypeExpr::Byte
            | TypeExpr::Bytes
            | TypeExpr::Literal(_)
            | TypeExpr::Vec(_)
            | TypeExpr::Map(_, _)
            | TypeExpr::Record { .. } => true,
            TypeExpr::Optional(inner) | TypeExpr::Newtype(_, inner) => self.type_is_definite(inner),
            TypeExpr::Union(members) => members.iter().all(|m| self.type_is_definite(m)),
            TypeExpr::Named(name) => {
                !Self::names_result(t)
                    && (self.variant_type_parts(name).is_some()
                        || self
                            .named_type_definition(name)
                            .is_some_and(|td| td.is_struct || td.is_enum))
            }
            _ => false,
        }
    }

    /// Whether a value inferred as `inferred` may be `constraint`, for the
    /// annotation-mismatch warning. A Map or Vec of unknown shape may be a
    /// record of a declared type: only its fields would tell.
    fn may_be(&self, constraint: &TypeExpr, inferred: &TypeExpr) -> bool {
        fn names_declared(t: &TypeExpr) -> bool {
            match t {
                TypeExpr::Named(_) => true,
                TypeExpr::Optional(inner) | TypeExpr::Newtype(_, inner) => names_declared(inner),
                TypeExpr::Union(members) => members.iter().any(names_declared),
                _ => false,
            }
        }
        self.types_are_compatible(constraint, inferred)
            || (matches!(inferred, TypeExpr::Map(_, _) | TypeExpr::Vec(_))
                && names_declared(constraint))
    }

    /// Warn when an annotation names a type the value can never be
    /// (`annotation-mismatch`). Plain annotations are not enforced at runtime,
    /// so a definite mismatch means either the annotation or the value is
    /// wrong. Conservative by construction: both sides must be definite
    /// (see `type_is_definite`), a union warns only when *no* member is
    /// compatible, and `All<...>` flow-shape annotations are exempt (the
    /// inferred type already reflects the collected shape they describe).
    fn warn_annotation_mismatch(
        &mut self,
        name: &str,
        annotation: &str,
        constraint: &TypeExpr,
        inferred: &TypeExpr,
        value: Option<&Value>,
        src: Option<&Source>,
    ) {
        let base = annotation.split('<').next().unwrap_or(annotation).trim();
        if base == "All" || base.ends_with("/All") {
            return;
        }
        if !self.type_is_definite(constraint) {
            return;
        }
        if let Some(value) = value
            && !matches!(constraint, TypeExpr::Function(_, _))
            && Self::type_expr_short_name(constraint).as_deref() != Some("Fn")
        {
            self.warn_function_never_called(Self::last_expression(value), Some((name, annotation)));
        }
        // A union's members are read one by one, so a union among them is
        // read as its own members.
        let mut alternatives = Vec::new();
        Self::flatten_union(inferred, &mut alternatives);
        let compatible = match inferred {
            TypeExpr::Union(_) => alternatives
                .iter()
                .any(|m| !self.type_is_definite(m) || self.may_be(constraint, m)),
            _ => {
                if !self.type_is_definite(inferred) {
                    return;
                }
                // A variant reads as the record it holds.
                self.may_be(constraint, inferred)
                    || self.variant_reads_through_to(constraint, inferred)
            }
        };
        // A refinement is checked here as at a parameter, which converts a
        // whole Dec.
        if compatible
            || (self.names_refinement(annotation) && self.dec_converts(constraint, inferred, value))
        {
            return;
        }
        let location = src.map(|s| self.source_to_error_location(s));
        self.errors.add_warning(CompilerError::AnnotationMismatch {
            name: name.to_string(),
            annotation: crate::lang::ast::display_inline_refinements(
                annotation,
                &self.refinement_displays,
            ),
            inferred: inferred.to_string(),
            location,
        });
    }

    fn apply_annotation_constraint(&self, actual: TypeExpr, constraint: &TypeExpr) -> TypeExpr {
        if matches!(constraint, TypeExpr::Map(_, _)) {
            return constraint.clone();
        }
        match &actual {
            TypeExpr::Record { .. } if self.types_are_compatible(constraint, &actual) => {
                self.record_with_constraint(actual, constraint)
            }
            TypeExpr::Any | TypeExpr::Map(_, _) => constraint.clone(),
            _ => constraint.clone(),
        }
    }

    fn apply_annotation_constraint_pure(
        &self,
        actual: TypeExpr,
        annotation: Option<&str>,
        namespace: &str,
        aliases: &AHashMap<String, String>,
    ) -> TypeExpr {
        let Some(annotation) = annotation else {
            return actual;
        };
        let constraint = self.parse_type_annotation_pure(annotation, namespace, aliases);
        if matches!(constraint, TypeExpr::Map(_, _)) {
            return constraint;
        }
        match &actual {
            TypeExpr::Record { .. } if self.types_are_compatible(&constraint, &actual) => {
                self.record_with_constraint(actual, &constraint)
            }
            TypeExpr::Any | TypeExpr::Map(_, _) => constraint,
            _ => constraint,
        }
    }

    fn record_with_constraint(&self, actual: TypeExpr, constraint: &TypeExpr) -> TypeExpr {
        let TypeExpr::Record {
            fields,
            open,
            type_name,
            nominal,
        } = actual
        else {
            return actual;
        };

        let constrained_name = match constraint {
            TypeExpr::Named(name) => Some(name.clone()),
            _ => type_name,
        };
        // A declared field the Map leaves out holds null: it is still a
        // known field.
        let mut fields = Arc::unwrap_or_clone(fields);
        if let TypeExpr::Named(name) = constraint
            && let Some(td) = self.named_type_definition(name)
            && td.is_struct
        {
            for (field, ty) in &td.fields {
                fields.entry(field.clone()).or_insert_with(|| ty.clone());
            }
        }

        TypeExpr::Record {
            fields: Arc::new(fields),
            open,
            type_name: constrained_name,
            nominal,
        }
    }

    /// What a constructor call `T({...})` returns for a map argument of
    /// type `actual`: a value of `T`, keeping the fields the map is known
    /// to hold beyond `T`'s own.
    fn constructed_record(&self, actual: TypeExpr, constructed: &TypeExpr) -> TypeExpr {
        let (TypeExpr::Record { fields, open, .. }, TypeExpr::Named(name)) = (&actual, constructed)
        else {
            return constructed.clone();
        };
        // A declared field the Map leaves out holds null: it is still a
        // known field.
        let mut fields = (**fields).clone();
        if let Some(td) = self.named_type_definition(name)
            && td.is_struct
        {
            for (field, ty) in &td.fields {
                fields.entry(field.clone()).or_insert_with(|| ty.clone());
            }
        }
        TypeExpr::Record {
            fields: Arc::new(fields),
            open: *open,
            type_name: Some(name.clone()),
            nominal: true,
        }
    }

    /// A record-payload variant built from a map or a constructed payload,
    /// `Media.Image({file: f, prompt: "p"})`: the variant, with its
    /// payload's declared fields and the argument's own, as a struct keeps
    /// the known extra fields its constructor is given.
    fn constructed_variant_record(
        &mut self,
        variant: &TypeExpr,
        arg: &TypeExpr,
    ) -> Option<TypeExpr> {
        let (TypeExpr::Named(name), TypeExpr::Record { fields: given, .. }) = (variant, arg) else {
            return None;
        };
        let (enum_fqn, variant_name) = self.variant_type_parts(name)?;
        let payload = self.variant_payload_type(&enum_fqn, &variant_name)?;
        let (mut fields, open) = match &payload {
            TypeExpr::Record { fields, open, .. } => ((**fields).clone(), *open),
            TypeExpr::Named(payload_name) => {
                let declared = self.named_type_definition(payload_name)?;
                if !declared.is_struct {
                    return None;
                }
                (declared.fields.clone(), false)
            }
            _ => return None,
        };
        for (key, field_type) in given.iter() {
            fields.insert(key.clone(), field_type.clone());
        }
        Some(TypeExpr::Record {
            fields: Arc::new(fields),
            open,
            type_name: Some(name.clone()),
            nominal: true,
        })
    }

    /// The declaration a type name resolves to, by its qualified name. A
    /// qualified name (`::ns/Name`, through an alias) is its own key. A bare
    /// one resolves as the VM resolves it: the current namespace's type or
    /// var import, else a core type. Only a bare name nothing qualifies
    /// falls back to the short-name entry, which merges every namespace's
    /// type of that name.
    fn named_type_definition(&self, name: &str) -> Option<&TypeDefinition> {
        if let Some(qualified) = self.declared_type_fqn(name) {
            return self.context.types.get(&qualified);
        }
        if name.contains('/') {
            return None;
        }
        self.context.types.get(name)
    }

    /// The qualified name of the declared type `name` names in the current
    /// namespace (see [`Self::named_type_definition`]), or `None` when it
    /// names no declared type.
    fn declared_type_fqn(&self, name: &str) -> Option<String> {
        let namespace = self.context.current_namespace.as_str();
        let qualified = if let Some((prefix, short)) = name.rsplit_once('/') {
            let prefix = self
                .context
                .resolve_alias(prefix)
                .map_or(prefix, String::as_str);
            let mut qualified = format!("{prefix}/{short}");
            for _ in 0..self.import_targets.len() {
                match self.import_targets.get(&qualified) {
                    Some(target) => qualified.clone_from(target),
                    None => break,
                }
            }
            qualified
        } else {
            let local = format!("{namespace}/{name}");
            if self.context.types.contains_key(&local) {
                local
            } else {
                self.qualified_type_name(name, namespace)
            }
        };
        self.context
            .types
            .contains_key(&qualified)
            .then_some(qualified)
    }

    /// The enum and variant a variant type name (`::ns/Enum.Variant`) is
    /// made of, when the enum is a declared one and has the variant.
    fn variant_type_parts(&self, name: &str) -> Option<(String, String)> {
        let (prefix, member) = match name.rsplit_once('/') {
            Some((prefix, member)) => (Some(prefix), member),
            None => (None, name),
        };
        let (enum_short, variant) = member.split_once('.')?;
        if enum_short.is_empty() || variant.is_empty() || variant.contains('.') {
            return None;
        }
        let enum_name = match prefix {
            Some(prefix) => format!("{prefix}/{enum_short}"),
            None => enum_short.to_string(),
        };
        let enum_fqn = self.declared_type_fqn(&enum_name)?;
        let declaration = self.context.types.get(&enum_fqn)?;
        (declaration.is_enum && self.declares_variant(&enum_fqn, declaration, variant))
            .then(|| (enum_fqn, variant.to_string()))
    }

    /// Whether two declared type names name the same type, or `actual` a
    /// variant of the enum `expected` names. As the VM's
    /// `declared_type_matches`: two qualified names must match in full, and
    /// only a bare name is compared by its short name.
    fn type_names_match(&self, expected: &str, actual: &str) -> bool {
        if expected == actual {
            return true;
        }
        let both_qualified = expected.contains('/') && actual.contains('/');
        let (expected_cmp, actual_cmp) = if both_qualified {
            (expected, actual)
        } else {
            (
                expected.rsplit('/').next().unwrap_or(expected),
                actual.rsplit('/').next().unwrap_or(actual),
            )
        };
        if expected_cmp == actual_cmp {
            return true;
        }
        // A variant is a value of its enum.
        actual_cmp
            .strip_prefix(expected_cmp)
            .is_some_and(|rest| rest.starts_with('.'))
            && self.variant_type_parts(actual).is_some()
    }

    pub fn known_fields_for_type(&self, base: &TypeExpr) -> Option<AHashMap<String, TypeExpr>> {
        match base {
            TypeExpr::Record { fields, .. } => Some((**fields).clone()),
            TypeExpr::Named(name) => self
                .named_type_definition(name)
                .filter(|td| td.is_struct)
                .map(|td| td.fields.clone()),
            TypeExpr::Optional(inner) | TypeExpr::Newtype(_, inner) => {
                self.known_fields_for_type(inner)
            }
            _ => None,
        }
    }

    /// Refine a type by walking a deep-path access (e.g. `event.data.fn` or
    /// `items[0]`).
    ///
    /// We only know the static structure of generic containers (`Vec<T>`,
    /// `Map<K, V>`); for everything else we conservatively return `Any` so the
    /// access succeeds without a false-positive type error. This is also the
    /// right answer for `Map<Any, Any>` — every key access returns `Any`.
    fn resolve_deep_path_type(
        &mut self,
        base: &TypeExpr,
        path: &crate::lang::ast::DeepPath,
        location: Option<&ErrorLocation>,
    ) -> TypeExpr {
        use crate::lang::ast::DeepPath;
        match path {
            DeepPath::Index(_) | DeepPath::DynamicIndex(_) => self.element_type(base),
            DeepPath::Key(key) => self.value_type(base, key, location),
            DeepPath::Append => base.clone(),
            DeepPath::Chain(head, tail) => {
                let head_type = self.resolve_deep_path_type(base, head, location);
                self.resolve_deep_path_type(&head_type, tail, location)
            }
        }
    }

    /// Element type for an indexed access. `Vec<T>` → `T`, anything else →
    /// `Any` (we don't model tuples or struct field access yet). An element
    /// of a Vec of several types (`[1, "a"]`) is `Any`: which one an index
    /// reads isn't known, and a union would refuse every one of them.
    fn element_type(&self, base: &TypeExpr) -> TypeExpr {
        match base {
            TypeExpr::Vec(inner) if matches!(**inner, TypeExpr::Union(_)) => TypeExpr::Any,
            TypeExpr::Vec(inner) => (**inner).clone(),
            TypeExpr::Optional(inner) | TypeExpr::Newtype(_, inner) => self.element_type(inner),
            TypeExpr::Union(variants) => {
                let resolved: Vec<_> = variants.iter().map(|v| self.element_type(v)).collect();
                TypeExpr::union_from(resolved)
            }
            _ => TypeExpr::Any,
        }
    }

    /// Value type for a keyed access. `Map<K, V>` → `V`; closed known
    /// records and struct types expose their declared/preserved fields.
    fn value_type(
        &mut self,
        base: &TypeExpr,
        key: &str,
        location: Option<&ErrorLocation>,
    ) -> TypeExpr {
        match base {
            TypeExpr::Map(_, val) => (**val).clone(),
            TypeExpr::Record {
                fields,
                open,
                type_name,
                ..
            } => {
                if let Some(field_type) = fields.get(key) {
                    field_type.clone()
                } else {
                    if !open {
                        // A plain Map literal's shape has no name of its own.
                        let shown = type_name.clone().unwrap_or_else(|| "Map".to_string());
                        self.add_unknown_field_warning(&shown, key, location.cloned());
                    }
                    TypeExpr::Any
                }
            }
            TypeExpr::Named(name) if self.variant_type_parts(name).is_some() => {
                // A record payload's fields read through its variant.
                let (enum_fqn, variant) = self.variant_type_parts(name).unwrap_or_default();
                match self.variant_payload_type(&enum_fqn, &variant) {
                    Some(payload) if self.payload_reads_through(&payload) => {
                        self.value_type(&payload, key, location)
                    }
                    _ => TypeExpr::Any,
                }
            }
            TypeExpr::Named(name) => {
                if let Some(type_def) = self.named_type_definition(name) {
                    // `Enum.Variant`. An open enum's variants may come from
                    // arrows anywhere; a lowercase key is a field read.
                    if type_def.is_enum
                        && (type_def.variants.contains(key)
                            || (type_def.enum_is_open && key.starts_with(char::is_uppercase)))
                    {
                        return base.clone();
                    }

                    if type_def.is_struct {
                        if let Some(field_type) = type_def.fields.get(key) {
                            return field_type.clone();
                        }
                        self.add_unknown_field_warning(name, key, location.cloned());
                    }
                }
                TypeExpr::Any
            }
            TypeExpr::Optional(inner) => {
                let inner_type = self.value_type(inner, key, location);
                TypeExpr::Optional(Arc::new(inner_type))
            }
            TypeExpr::Newtype(_, inner) => self.value_type(inner, key, location),
            TypeExpr::Union(variants) => {
                if variants
                    .iter()
                    .any(|v| matches!(v, TypeExpr::Any | TypeExpr::Map(_, _)))
                {
                    return TypeExpr::Any;
                }
                // A field read off a union warns only when no member can
                // have the field: packages declare `Response | HttpError`
                // for calls whose error comes back as an Err, so the read
                // only ever sees the member that declares it. A member that
                // has no fields at all (`Null`, `Str`) can't have it either,
                // so it doesn't stand for the field: `Draft | Null` warns
                // as `Draft?` does.
                let has_no_fields = |v: &TypeExpr| {
                    matches!(
                        v,
                        TypeExpr::Null
                            | TypeExpr::Str
                            | TypeExpr::Int
                            | TypeExpr::Dec
                            | TypeExpr::Bool
                            | TypeExpr::Byte
                            | TypeExpr::Bytes
                            | TypeExpr::Literal(_)
                            | TypeExpr::Vec(_)
                    )
                };
                if variants.iter().all(has_no_fields) {
                    return TypeExpr::Any;
                }
                let warnings_before = self.errors.warnings.len();
                let mut some_member_has_field = false;
                let resolved: Vec<_> = variants
                    .iter()
                    .filter(|v| !has_no_fields(v))
                    .map(|v| {
                        let before = self.errors.warnings.len();
                        let field_type = self.value_type(v, key, location);
                        some_member_has_field |= self.errors.warnings.len() == before;
                        field_type
                    })
                    .collect();
                if some_member_has_field {
                    self.errors.warnings.truncate(warnings_before);
                } else {
                    // One read, one warning.
                    self.errors
                        .warnings
                        .truncate(warnings_before.saturating_add(1));
                }
                TypeExpr::union_from(resolved)
            }
            _ => TypeExpr::Any,
        }
    }

    fn add_unknown_field_warning(
        &mut self,
        type_name: &str,
        field_name: &str,
        location: Option<ErrorLocation>,
    ) {
        self.errors.add_warning(CompilerError::UnknownField {
            type_name: Self::short_type_name(type_name),
            field_name: field_name.to_string(),
            location,
        });
    }

    /// Walk a match arm's body. Inside an `Enum.Variant` arm the arm's
    /// binding holds that variant's payload. The matched name keeps the
    /// variant. It is bound to the payload type for a record payload, whose
    /// fields read through it, and otherwise to the variant's own type, so
    /// that using it as the payload is reported (`variant-as-payload`). A
    /// binding whose type the pattern doesn't tell is bound as `Any`, so it
    /// still shadows an outer name or a function of the same name.
    ///
    /// `held` is what a union-typed subject holds inside this arm, as
    /// [`Self::arm_subject_types`] works it out.
    fn infer_match_arm_body(
        &mut self,
        arm: &MatchArm,
        subject: Option<&str>,
        held: Option<TypeExpr>,
    ) -> TypeExpr {
        let mut reads_through = false;
        let (payload, matched) = match (&arm.type_name, &arm.variant) {
            // In a `Result.Err` arm the name holds what the Err carries,
            // which no declaration types: not the success type the name
            // had before the match.
            (Some(_), Some(variant))
                if arm.alternatives.is_empty()
                    && variant == "Err"
                    && self.atom_names_result(&arm.type_name, &arm.variant) =>
            {
                (Some(TypeExpr::Any), Some(TypeExpr::Any))
            }
            (Some(type_name), Some(variant)) if arm.alternatives.is_empty() => {
                let payload = self.variant_payload_type(type_name, variant);
                // The name still holds the variant, which the VM dispatches
                // by its tag; a record payload's fields read through it, and
                // a parameter of the payload's type takes it (see
                // `variant_reads_through_to`).
                let matched = match &payload {
                    Some(payload) if self.payload_reads_through(payload) => {
                        reads_through = true;
                        self.variant_type(type_name, variant)
                            .or_else(|| Some(payload.clone()))
                    }
                    Some(_) => self.variant_type(type_name, variant),
                    None => None,
                };
                (payload, matched)
            }
            // A type arm, or the default arm: the binding of a type arm
            // holds the same value the matched name does.
            _ => (held.clone().filter(|_| arm.type_name.is_some()), held),
        };
        let read_through = subject.filter(|_| reads_through && matched.is_some());
        let mut bindings: Vec<(&str, TypeExpr)> = Vec::new();
        if let (Some(name), Some(matched)) = (subject, matched) {
            bindings.push((name, matched));
        }
        if let Some(name) = arm.binding.as_deref() {
            bindings.push((name, payload.unwrap_or(TypeExpr::Any)));
        }
        // An arm's body is a scope of its own at run time: what it binds
        // doesn't outlive the arm.
        self.context.push_scope();
        for (name, ty) in bindings {
            self.context.add_variable(name.to_string(), ty);
        }
        if let Some(name) = read_through {
            self.read_through_names.push(name.to_string());
        }
        let body_type = self.infer_value_type(&arm.body);
        if read_through.is_some() {
            self.read_through_names.pop();
        }
        self.context.pop_scope();
        body_type
    }

    /// Bind each variable `condition` tests to what it can hold when the
    /// condition holds, or when it doesn't, adding what each had before to
    /// `replaced` for [`Self::widen`] to put back. Only a variable declared
    /// or inferred as a union (`T?` too) is narrowed.
    fn narrow(&mut self, condition: &Value, holds: bool, replaced: &mut Vec<(String, TypeExpr)>) {
        let variable = |value: &Value| match value {
            Value::Ref(Ref::Var(var_ref)) if var_ref.var.deep_path.is_none() => {
                Some(var_ref.var.sym.name().to_string())
            }
            _ => None,
        };
        if let Some(name) = variable(condition) {
            // Null is falsy, and so are `false` and an Err.
            if holds {
                self.narrow_variable(&name, "Null", false, replaced);
            }
            return;
        }
        let (call, piped) = match condition {
            Value::FnCall(call) => (call, None),
            // `x |> is-str()` tests as `is-str(x)` does.
            Value::Flow(flow)
                if flow.flow_type == FlowType::Pipe && flow.result_modifier.is_none() =>
            {
                match flow.expressions.as_slice() {
                    [head, Value::FnCall(call)] => (call, Some(head)),
                    _ => return,
                }
            }
            _ => return,
        };
        if call.result_path.is_some() || call.args.iter().any(|arg| arg.spread) {
            return;
        }
        let Some(test) = self.condition_test(call) else {
            return;
        };
        let args: Vec<&Value> = piped
            .into_iter()
            .chain(call.args.iter().map(|arg| &arg.value))
            .collect();
        let is_null = |value: &Value| matches!(value, Value::Val(Val::Null, _));
        let (tested, type_name, holds) = match (test, args.as_slice()) {
            ("not", [condition]) => return self.narrow(condition, !holds, replaced),
            ("is-truthy", [condition]) => return self.narrow(condition, holds, replaced),
            // Every condition of an `and` that holds does, and none of an
            // `or` that doesn't.
            ("and", conditions) if holds => {
                for condition in conditions {
                    self.narrow(condition, true, replaced);
                }
                return;
            }
            ("or", conditions) if !holds => {
                for condition in conditions {
                    self.narrow(condition, false, replaced);
                }
                return;
            }
            // Otherwise one of them decided it, and which isn't known.
            ("and" | "or", conditions) => {
                return self.narrow_to_any_of(conditions, holds, replaced);
            }
            ("eq", [tested, null] | [null, tested]) if is_null(null) => (tested, "Null", holds),
            ("ne", [tested, null] | [null, tested]) if is_null(null) => (tested, "Null", !holds),
            ("is-type", [tested, type_ref]) => {
                let named = match type_ref {
                    Value::Ref(Ref::Var(var_ref)) if var_ref.var.deep_path.is_none() => {
                        var_ref.var.sym.name()
                    }
                    Value::Ref(Ref::Ns(ns_ref)) => {
                        ns_ref.function_name.as_deref().unwrap_or_default()
                    }
                    _ => "",
                };
                (tested, named, holds)
            }
            ("is-null", [tested]) => (tested, "Null", holds),
            ("is-some", [tested]) => (tested, "Null", !holds),
            ("is-str", [tested]) => (tested, "Str", holds),
            ("is-int", [tested]) => (tested, "Int", holds),
            ("is-dec", [tested]) => (tested, "Dec", holds),
            ("is-bool", [tested]) => (tested, "Bool", holds),
            ("is-vec", [tested]) => (tested, "Vec", holds),
            ("is-map", [tested]) => (tested, "Map", holds),
            ("is-bytes", [tested]) => (tested, "Bytes", holds),
            _ => return,
        };
        if let Some(name) = variable(tested) {
            let type_name = type_name.to_string();
            self.narrow_variable(&name, &type_name, holds, replaced);
        }
    }

    /// Narrow each variable every one of `conditions` tests to what any of
    /// them leaves it.
    fn narrow_to_any_of(
        &mut self,
        conditions: &[&Value],
        holds: bool,
        replaced: &mut Vec<(String, TypeExpr)>,
    ) {
        let mut left: Vec<AHashMap<String, TypeExpr>> = Vec::new();
        for condition in conditions {
            let mut tried = Vec::new();
            self.narrow(condition, holds, &mut tried);
            left.push(
                tried
                    .iter()
                    .filter_map(|(name, _)| {
                        Some((name.clone(), self.context.get_variable_type(name)?.clone()))
                    })
                    .collect(),
            );
            self.widen(tried);
        }
        let Some((first, rest)) = left.split_first() else {
            return;
        };
        for (name, ty) in first {
            let Some(others) = rest
                .iter()
                .map(|types| types.get(name).cloned())
                .collect::<Option<Vec<_>>>()
            else {
                continue;
            };
            let any = Self::union_of(std::iter::once(ty.clone()).chain(others));
            if let Some(before) = self.context.replace_variable_type(name, any) {
                replaced.push((name.clone(), before));
            }
        }
    }

    /// Bind `name` to what it can hold when a test that it is a `type_name`
    /// holds, or doesn't.
    fn narrow_variable(
        &mut self,
        name: &str,
        type_name: &str,
        holds: bool,
        replaced: &mut Vec<(String, TypeExpr)>,
    ) {
        let Some(members) = self.subject_union_members(Some(name)) else {
            return;
        };
        let (taken, left): (Vec<TypeExpr>, Vec<TypeExpr>) = members
            .iter()
            .cloned()
            .partition(|member| Self::type_arm_takes(type_name, member, &members));
        let narrowed = if !holds {
            left
        } else if taken.is_empty() {
            // A refinement or another type no member is by name: the value
            // is one, whatever its declaration says.
            vec![TypeExpr::Any]
        } else {
            taken
        };
        if narrowed.is_empty() {
            return;
        }
        if let Some(before) = self
            .context
            .replace_variable_type(name, Self::union_with_null(narrowed))
        {
            replaced.push((name.to_string(), before));
        }
    }

    /// Put back the types [`Self::narrow`] replaced.
    fn widen(&mut self, replaced: Vec<(String, TypeExpr)>) {
        for (name, before) in replaced.into_iter().rev() {
            self.context.replace_variable_type(&name, before);
        }
    }

    /// The core function a condition calls, when it is one [`Self::narrow`]
    /// reads.
    fn condition_test(&self, call: &FnCall) -> Option<&'static str> {
        const TESTS: [(&str, &str); 17] = [
            ("not", "::hot::bool"),
            ("and", "::hot::bool"),
            ("or", "::hot::bool"),
            ("is-truthy", "::hot::bool"),
            ("eq", "::hot::cmp"),
            ("ne", "::hot::cmp"),
            ("is-type", "::hot::type"),
            ("is-null", "::hot::type"),
            ("is-some", "::hot::type"),
            ("is-str", "::hot::type"),
            ("is-int", "::hot::type"),
            ("is-dec", "::hot::type"),
            ("is-bool", "::hot::type"),
            ("is-vec", "::hot::type"),
            ("is-map", "::hot::type"),
            ("is-bytes", "::hot::type"),
            ("if", "::hot::bool"),
        ];
        let name = self.extract_function_name(call)?;
        let short = name.rsplit('/').next().unwrap_or(&name);
        if !TESTS.iter().any(|(test, _)| *test == short)
            || (!name.starts_with("::") && self.context.is_shadowing_local(&name))
        {
            return None;
        }
        let name = self
            .namespace_callee(call)
            .or_else(|| self.resolve_aliased_function_name(&name))
            .unwrap_or(name);
        TESTS
            .into_iter()
            .find(|(short, home)| self.calls_core_function(&name, short, home))
            .map(|(short, _)| short)
    }

    /// Infer a call's arguments. `if`, `and` and `or` run one only when the
    /// conditions before it came out as they did, which narrows the
    /// variables they test.
    fn infer_call_arguments(&mut self, fn_call: &FnCall) -> Vec<TypeExpr> {
        let test = match self.condition_test(fn_call) {
            Some(test @ ("if" | "and" | "or")) => Some(test),
            _ => None,
        };
        let mut arg_types = Vec::with_capacity(fn_call.args.len());
        let mut replaced = Vec::new();
        for (i, arg) in fn_call.args.iter().enumerate() {
            arg_types.push(self.infer_argument_type(&arg.value));
            match test {
                Some("and") => self.narrow(&arg.value, true, &mut replaced),
                Some("or") => self.narrow(&arg.value, false, &mut replaced),
                // `if(condition, then, else)`; a piped condition isn't read.
                Some("if") if !self.in_pipe_flow && i < 2 => {
                    self.widen(std::mem::take(&mut replaced));
                    self.narrow(&fn_call.args[0].value, i == 0, &mut replaced);
                }
                _ => {}
            }
        }
        self.widen(replaced);
        arg_types
    }

    /// The type of a matched name inside an `Enum.Variant` arm whose payload
    /// isn't a record. `None` for `Result`, whose arms bind the name to the
    /// payload itself.
    fn variant_type(&self, enum_name: &str, variant: &str) -> Option<TypeExpr> {
        if self.atom_names_result(&Some(enum_name.to_string()), &None) {
            return None;
        }
        let enum_fqn = self.enum_fqn(enum_name)?;
        Some(TypeExpr::Named(format!("{enum_fqn}.{variant}")))
    }

    /// The variants `ty` can be whose payload can only be reached by binding
    /// it.
    fn plain_variants_in(&mut self, ty: &TypeExpr) -> Vec<PlainVariant> {
        let mut found = Vec::new();
        self.collect_plain_variants(ty, &mut found);
        found
    }

    fn collect_plain_variants(&mut self, ty: &TypeExpr, found: &mut Vec<PlainVariant>) {
        match ty {
            TypeExpr::Union(members) => {
                for member in members.iter() {
                    self.collect_plain_variants(member, found);
                }
            }
            TypeExpr::Optional(inner) | TypeExpr::Newtype(_, inner) => {
                self.collect_plain_variants(inner, found)
            }
            TypeExpr::Named(name) => {
                let Some((enum_name, variant)) = name.rsplit_once('.') else {
                    return;
                };
                if found.iter().any(|known| known.type_name == *name)
                    || self.variant_type(enum_name, variant).is_none()
                {
                    return;
                }
                if let Some(payload) = self.variant_payload_type(enum_name, variant)
                    && !self.payload_reads_through(&payload)
                {
                    found.push(PlainVariant {
                        type_name: name.clone(),
                        display: Self::short_type_name(name),
                        payload,
                    });
                }
            }
            _ => {}
        }
    }

    /// Whether a payload's fields read through its variant: it is always a
    /// record.
    fn payload_reads_through(&self, payload: &TypeExpr) -> bool {
        match payload {
            TypeExpr::Union(members) => members.iter().all(|m| self.is_record_type(m)),
            // `Shipped?`: a record, or null, whose fields read as null.
            TypeExpr::Optional(inner) | TypeExpr::Newtype(_, inner) => {
                self.payload_reads_through(inner)
            }
            _ => self.is_record_type(payload),
        }
    }

    /// Whether `expected` calls for `variant`'s payload: it takes a value of
    /// the payload's type, and doesn't take the variant.
    fn expects_payload(&self, expected: &TypeExpr, variant: &PlainVariant) -> bool {
        !self.takes_variant(expected, variant) && self.takes_payload(expected, &variant.payload)
    }

    /// Whether `expected` takes `variant` as it is: it takes anything, or
    /// names the variant or its enum, or there's an arrow to it.
    fn takes_variant(&self, expected: &TypeExpr, variant: &PlainVariant) -> bool {
        match expected {
            TypeExpr::Any => true,
            TypeExpr::Optional(inner)
            | TypeExpr::Lazy(inner)
            | TypeExpr::Variadic(inner)
            | TypeExpr::Newtype(_, inner) => self.takes_variant(inner, variant),
            TypeExpr::Union(members) => members.iter().any(|m| self.takes_variant(m, variant)),
            _ if Self::names_result(expected) => true,
            TypeExpr::Named(_) => {
                let actual = TypeExpr::Named(variant.type_name.clone());
                self.types_are_compatible(expected, &actual)
                    || self.coercion_available(&actual, expected)
            }
            _ => false,
        }
    }

    /// Whether `expected` takes a value of a variant's `payload` type. This
    /// asks more of a declared type than `types_are_compatible` does, which
    /// lets any `Vec` or `Map` flow into one: a payload of `Vec` says nothing
    /// about a parameter declared `User`.
    fn takes_payload(&self, expected: &TypeExpr, payload: &TypeExpr) -> bool {
        match (expected, payload) {
            (TypeExpr::Any, _) => false,
            (
                TypeExpr::Optional(inner)
                | TypeExpr::Lazy(inner)
                | TypeExpr::Variadic(inner)
                | TypeExpr::Newtype(_, inner),
                _,
            ) => self.takes_payload(inner, payload),
            (TypeExpr::Union(members), _) => members.iter().any(|m| self.takes_payload(m, payload)),
            (_, TypeExpr::Union(members)) => {
                members.iter().any(|m| self.takes_payload(expected, m))
            }
            (_, TypeExpr::Optional(inner)) => self.takes_payload(expected, inner),
            (
                TypeExpr::Named(_) | TypeExpr::Generic(_, _),
                TypeExpr::Named(_) | TypeExpr::Generic(_, _),
            ) => self.types_are_compatible(expected, payload),
            (TypeExpr::Named(_) | TypeExpr::Generic(_, _), _) => false,
            // `Any` can be anything `expected` takes, and the variant can't.
            (_, TypeExpr::Any) => true,
            // The element types don't matter: the variant isn't a collection.
            (TypeExpr::Vec(_), TypeExpr::Vec(_)) | (TypeExpr::Map(_, _), TypeExpr::Map(_, _)) => {
                true
            }
            _ => self.types_are_compatible(expected, payload),
        }
    }

    fn warn_variant_as_payload(
        &mut self,
        variant: &PlainVariant,
        message: String,
        location: Option<ErrorLocation>,
    ) {
        if self.warned_at("variant-as-payload", &location) {
            return;
        }
        self.errors.add_warning(CompilerError::Constraint {
            code: "variant-as-payload",
            message,
            help: Some(format!(
                "bind the payload in the arm: `{} (payload) =>`",
                variant.display
            )),
            warning: true,
            location,
        });
    }

    /// Where `variant` was last read by name, or else `fallback`.
    fn variant_location(
        &self,
        variant: &PlainVariant,
        fallback: Option<&Source>,
    ) -> Option<ErrorLocation> {
        self.variant_reads
            .get(&variant.type_name)
            .or(fallback)
            .map(|src| self.source_to_error_location(src))
    }

    /// `variant-as-payload` for a value declared `constraint`: a return type
    /// or a binding's annotation. `how` says what the value is, as in
    /// "returned as". Every variant `inferred` can be is checked.
    fn check_variant_result(
        &mut self,
        how: &str,
        constraint: &TypeExpr,
        inferred: &TypeExpr,
        src: Option<&Source>,
    ) {
        for variant in self.plain_variants_in(inferred) {
            if !self.expects_payload(constraint, &variant) {
                continue;
            }
            let message = format!(
                "`{}` is {how} `{constraint}`, which takes its `{}` payload, not the variant",
                variant.display, variant.payload
            );
            let location = self.variant_location(&variant, src);
            self.warn_variant_as_payload(&variant, message, location);
        }
    }

    /// `variant-as-payload` for a call's arguments, and for `piped`, the
    /// value a pipe passes first. An overload that takes the variant settles
    /// it, as the call may reach that one.
    fn check_variant_arguments(
        &mut self,
        fn_call: &FnCall,
        arg_types: &[TypeExpr],
        piped: Option<&TypeExpr>,
        signatures: &[FunctionSignature],
    ) {
        let offset = usize::from(self.in_pipe_flow);
        let arity = fn_call.args.len() + offset;
        let mut passed: Vec<(usize, &TypeExpr, Option<&Source>)> = Vec::new();
        if let Some(piped) = piped {
            passed.push((0, piped, fn_call.src.as_ref()));
        }
        for (i, (arg, arg_type)) in fn_call.args.iter().zip(arg_types).enumerate() {
            // A spread makes the later positions unknown.
            if arg.spread {
                break;
            }
            passed.push((
                i + offset,
                arg_type,
                arg.src.as_ref().or(fn_call.src.as_ref()),
            ));
        }
        for (position, passed_type, src) in passed {
            for variant in self.plain_variants_in(passed_type) {
                let mut declared = None;
                let mut takes_variant = false;
                for sig in signatures {
                    let count = sig.parameter_types.len();
                    let fits = if sig.variadic {
                        arity + 1 >= count
                    } else {
                        arity == count
                    };
                    let param = sig
                        .parameter_types
                        .get(position)
                        .or_else(|| sig.parameter_types.last().filter(|_| sig.variadic))
                        .filter(|_| fits);
                    let Some(param) = param else {
                        continue;
                    };
                    takes_variant |= self.takes_variant(param, &variant);
                    if self.takes_payload(param, &variant.payload) {
                        declared = declared.or(Some(param));
                    }
                }
                let Some(declared) = declared.filter(|_| !takes_variant) else {
                    continue;
                };
                let declared = match declared {
                    TypeExpr::Lazy(inner) | TypeExpr::Variadic(inner) => &**inner,
                    other => other,
                };
                let message = format!(
                    "`{}` is passed to a parameter declared `{declared}`, which takes its `{}` \
                     payload, not the variant",
                    variant.display, variant.payload
                );
                let location = src.map(|s| self.source_to_error_location(s));
                self.warn_variant_as_payload(&variant, message, location);
            }
        }
    }

    /// `variant-as-payload` for a record's fields, given by name. A field's
    /// value is a bare name here: other expressions in a Map literal aren't
    /// walked.
    fn check_variant_fields(
        &mut self,
        record: &TypeExpr,
        fn_call: &FnCall,
        passed: &[PassedArg<'_>],
    ) {
        let Some(Value::Val(Val::Map(entries), _)) = passed.first().and_then(|arg| arg.value)
        else {
            return;
        };
        let Some(fields) = self.known_fields_for_type(record) else {
            return;
        };
        for (key, value) in entries.iter() {
            let (Val::Str(field), Val::Box(boxed)) = (key, value) else {
                continue;
            };
            let Some(crate::lang::ast::AstNode(given @ Value::Ref(Ref::Var(_)))) =
                boxed.as_any().downcast_ref()
            else {
                continue;
            };
            let Some(declared) = fields.get(field.as_ref()) else {
                continue;
            };
            let given_type = self.infer_value_type(given);
            for variant in self.plain_variants_in(&given_type) {
                if !self.expects_payload(declared, &variant) {
                    continue;
                }
                let message = format!(
                    "`{}` is given to field `{field}` declared `{declared}`, which takes its \
                     `{}` payload, not the variant",
                    variant.display, variant.payload
                );
                let location = self.variant_location(&variant, fn_call.src.as_ref());
                self.warn_variant_as_payload(&variant, message, location);
            }
        }
    }

    /// `variant-as-payload` for a `${...}` part. A template takes any value,
    /// but text for a variant holding a scalar is the variant's own form, not
    /// the scalar: `::ns/Enum.Variant("reason")`.
    fn check_variant_in_template(&mut self, part_type: &TypeExpr) {
        let scalar = TypeExpr::union_from(vec![
            TypeExpr::Str,
            TypeExpr::Int,
            TypeExpr::Dec,
            TypeExpr::Bool,
        ]);
        for variant in self.plain_variants_in(part_type) {
            if !self.takes_payload(&scalar, &variant.payload) {
                continue;
            }
            let message = format!(
                "`{}` in a template shows the variant, not its `{}` payload",
                variant.display, variant.payload
            );
            let location = self.variant_location(&variant, None);
            self.warn_variant_as_payload(&variant, message, location);
        }
    }

    /// Whether `ty` is a record: a record shape or a named struct.
    fn is_record_type(&self, ty: &TypeExpr) -> bool {
        match ty {
            TypeExpr::Record { .. } => true,
            TypeExpr::Named(name) => self
                .named_type_definition(name)
                .is_some_and(|td| td.is_struct),
            _ => false,
        }
    }

    /// What a `match` subject typed as a union holds inside each of `arms`.
    ///
    /// A type arm holds the members it names: `HttpError =>` on
    /// `Response | HttpError` the one, `Int | Dec =>` on `Int | Dec | Str`
    /// the two. In a first-match `match` the default arm holds the members
    /// no earlier arm takes whole, as a value of any other member never
    /// reaches it. `None` for an arm that tells no more than the declared
    /// type does: a variant or value arm, an arm naming no member, and
    /// every arm when the subject is not a variable typed as a union.
    fn arm_subject_types(
        &self,
        subject: Option<&str>,
        arms: &[&MatchArm],
        first_match: bool,
    ) -> Vec<Option<TypeExpr>> {
        let Some(members) = self.subject_union_members(subject) else {
            return vec![None; arms.len()];
        };
        let select = |chosen: &[bool]| -> Vec<TypeExpr> {
            members
                .iter()
                .zip(chosen)
                .filter(|(_, chosen)| **chosen)
                .map(|(member, _)| member.clone())
                .collect()
        };
        // Members no earlier arm has taken whole.
        let mut left = vec![true; members.len()];
        let mut held = Vec::with_capacity(arms.len());
        for arm in arms {
            let is_default = arm.type_name.is_none()
                && arm.variant.is_none()
                && arm.value_literal.is_none()
                && arm.alternatives.is_empty();
            if is_default {
                let rest = select(&left);
                let tells = first_match && !rest.is_empty() && rest.len() < members.len();
                held.push(tells.then(|| Self::union_with_null(rest)));
                continue;
            }
            let mut taken = vec![false; members.len()];
            let mut only_types = true;
            for (type_name, variant, value_literal) in Self::arm_atoms(arm) {
                match (type_name, variant, value_literal) {
                    // A value arm takes the literal member it equals whole.
                    (_, _, Some(literal)) => {
                        only_types = false;
                        let Value::Val(val, _) = literal.as_ref() else {
                            continue;
                        };
                        for (member, taken) in members.iter().zip(&mut taken) {
                            *taken |= match member {
                                TypeExpr::Literal(lit) => Self::literal_equals_val(lit, val),
                                TypeExpr::Null => matches!(val, Val::Null),
                                _ => false,
                            };
                        }
                    }
                    (Some(type_name), None, None) => {
                        if Self::short_type_name(type_name) == "Any" {
                            only_types = false;
                            taken.fill(true);
                            continue;
                        }
                        for (member, taken) in members.iter().zip(&mut taken) {
                            *taken |= Self::type_arm_takes(type_name, member, &members);
                        }
                    }
                    // A variant arm takes part of its enum.
                    _ => only_types = false,
                }
            }
            let named = select(&taken);
            held.push((only_types && !named.is_empty()).then(|| Self::union_with_null(named)));
            for (left, taken) in left.iter_mut().zip(&taken) {
                *left &= !taken;
            }
        }
        held
    }

    /// The members of the type a `match` subject is declared or inferred
    /// as: those of a union, `T?` standing for `T | Null`. `None` when the
    /// subject is not a variable typed as a union, or a member may be any
    /// value.
    fn subject_union_members(&self, subject: Option<&str>) -> Option<Vec<TypeExpr>> {
        fn collect(ty: &TypeExpr, members: &mut Vec<TypeExpr>) {
            match ty {
                TypeExpr::Union(parts) => parts.iter().for_each(|part| collect(part, members)),
                TypeExpr::Optional(inner) => {
                    collect(inner, members);
                    collect(&TypeExpr::Null, members);
                }
                other => {
                    if !members.contains(other) {
                        members.push(other.clone());
                    }
                }
            }
        }
        let declared = self.context.get_variable_type(subject?)?;
        if !matches!(declared, TypeExpr::Union(_) | TypeExpr::Optional(_)) {
            return None;
        }
        let mut members = Vec::new();
        collect(declared, &mut members);
        (members.len() > 1 && !members.contains(&TypeExpr::Any)).then_some(members)
    }

    /// Whether a type arm naming `type_name` takes every value of `member`,
    /// one of the `members` of the subject's union, and no value of another
    /// member. A built-in name takes the built-in member and its literals:
    /// the runtime matches a type arm on the value's exact type, so `Int`
    /// never takes a `Dec`, nor `Map` a typed record. Any other name takes
    /// the declared type of that short name, as exhaustiveness matches
    /// them, so an imported or qualified arm name finds its type. It takes
    /// none when two members share the name.
    fn type_arm_takes(type_name: &str, member: &TypeExpr, members: &[TypeExpr]) -> bool {
        fn declared_name(member: &TypeExpr) -> Option<String> {
            match member {
                TypeExpr::Named(name)
                | TypeExpr::Record {
                    type_name: Some(name),
                    ..
                } => Some(TypeChecker::short_type_name(name)),
                _ => None,
            }
        }
        let short = Self::short_type_name(type_name);
        let built_in = match member.base() {
            TypeExpr::Int | TypeExpr::Literal(LiteralType::Int(_)) => "Int",
            TypeExpr::Dec | TypeExpr::Literal(LiteralType::Dec(_)) => "Dec",
            TypeExpr::Str | TypeExpr::Literal(LiteralType::Str(_)) => "Str",
            TypeExpr::Bool | TypeExpr::Literal(LiteralType::Bool(_)) => "Bool",
            TypeExpr::Null | TypeExpr::Literal(LiteralType::Null) => "Null",
            TypeExpr::Vec(_) => "Vec",
            TypeExpr::Map(_, _)
            | TypeExpr::Record {
                type_name: None, ..
            } => "Map",
            TypeExpr::Bytes => "Bytes",
            _ => {
                return declared_name(member).is_some_and(|name| {
                    name == short
                        && members
                            .iter()
                            .filter(|other| declared_name(other).as_ref() == Some(&name))
                            .count()
                            == 1
                });
            }
        };
        short == built_in
    }

    /// One type for a value that may have any of `types`, with a `Null`
    /// among other members read back as `T?`.
    fn union_with_null(mut types: Vec<TypeExpr>) -> TypeExpr {
        let before = types.len();
        types.retain(|t| *t != TypeExpr::Null);
        if types.is_empty() {
            return TypeExpr::Null;
        }
        let had_null = types.len() < before;
        let union = Self::union_of(types);
        if had_null {
            TypeExpr::Optional(Arc::new(union))
        } else {
            union
        }
    }

    /// The declared payload type of `enum_name.variant`, resolved in the
    /// enum's own namespace. `None` for payload-free variants and for names
    /// that are not known enums.
    fn variant_payload_type(&mut self, enum_name: &str, variant: &str) -> Option<TypeExpr> {
        let enum_fqn = self.enum_fqn(enum_name)?;
        let td = self
            .named_type_definition(&enum_fqn)
            .filter(|td| td.is_enum)?;
        let payload = td.variant_payloads.get(variant)?.clone();
        let enum_ns = td.declaring_namespace.clone();
        if let Some(builtin) = self.try_resolve_builtin_type(&payload) {
            return Some(builtin);
        }
        let payload_fqn = self.resolve_to_fqn(&payload, &enum_ns);
        if let Some(declared) = self.qualified_types.get(&payload_fqn) {
            return Some(declared.clone());
        }
        // A type expression: `Vec<Ask>`, `Ask?`, `Int | Dec`.
        payload
            .contains(['<', '?', '|'])
            .then(|| self.parse_type_annotation_in(&payload, &enum_ns))
    }

    /// The qualified name of the type `enum_name` resolves to.
    fn enum_fqn(&self, enum_name: &str) -> Option<String> {
        match self
            .try_resolve_local_type(enum_name)
            .or_else(|| self.try_resolve_core_type(enum_name))
            .or_else(|| self.try_resolve_namespaced_type(enum_name))?
        {
            TypeExpr::Named(enum_fqn) => Some(enum_fqn),
            _ => None,
        }
    }

    /// Whether `ty` is the `Result` type itself (not one of its variants).
    fn names_result(ty: &TypeExpr) -> bool {
        let name = match ty {
            TypeExpr::Named(name) | TypeExpr::Generic(name, _) => name.as_str(),
            _ => return false,
        };
        name.strip_prefix("::hot::type/").unwrap_or(name) == "Result"
    }

    /// Check if two types are compatible (for assignment, parameter passing, etc.)
    pub fn types_are_compatible(&self, expected: &TypeExpr, actual: &TypeExpr) -> bool {
        self.compare_steps.set(0);
        self.type_fits(expected, actual)
    }

    /// What `ty` holds when it isn't null: `T` for `T?`, and the other
    /// members for a union with `Null`. `T | Null` is `T?` written out, so
    /// every rule for a nullable value goes through here. `None` for a type
    /// that takes no null, or nothing else.
    fn without_null(ty: &TypeExpr) -> Option<TypeExpr> {
        let is_null =
            |t: &TypeExpr| matches!(t, TypeExpr::Null | TypeExpr::Literal(LiteralType::Null));
        match ty {
            TypeExpr::Optional(inner) => {
                Some(Self::without_null(inner).unwrap_or_else(|| (**inner).clone()))
            }
            TypeExpr::Union(members) if members.iter().any(is_null) => {
                let mut rest: Vec<TypeExpr> =
                    members.iter().filter(|m| !is_null(m)).cloned().collect();
                match rest.len() {
                    0 => None,
                    1 => rest.pop(),
                    _ => Some(TypeExpr::union_from(rest)),
                }
            }
            _ => None,
        }
    }

    /// Whether both types are one shared node, which takes itself.
    fn is_same_node(a: &TypeExpr, b: &TypeExpr) -> bool {
        match (a, b) {
            (TypeExpr::Vec(a), TypeExpr::Vec(b))
            | (TypeExpr::Optional(a), TypeExpr::Optional(b))
            | (TypeExpr::Newtype(_, a), TypeExpr::Newtype(_, b)) => Arc::ptr_eq(a, b),
            (TypeExpr::Map(a, c), TypeExpr::Map(b, d)) => Arc::ptr_eq(a, b) && Arc::ptr_eq(c, d),
            (TypeExpr::Union(a), TypeExpr::Union(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }

    fn type_fits(&self, expected: &TypeExpr, actual: &TypeExpr) -> bool {
        // Two aliases nested many levels deep share their nodes, but walking
        // both visits every path through them.
        let steps = self.compare_steps.get();
        if steps > MAX_COMPARE_STEPS || Self::is_same_node(expected, actual) {
            return true;
        }
        self.compare_steps.set(steps + 1);
        match (expected, actual) {
            // Any is compatible with everything
            (TypeExpr::Any, _) | (_, TypeExpr::Any) => true,

            // Any value is implicitly an Ok, so every type is a `Result`.
            (expected, _) if Self::names_result(expected) => true,

            // Exact matches
            (TypeExpr::Null, TypeExpr::Null) => true,
            (TypeExpr::Bool, TypeExpr::Bool) => true,
            (TypeExpr::Int, TypeExpr::Int) => true,
            (TypeExpr::Dec, TypeExpr::Dec) => true,
            (TypeExpr::Str, TypeExpr::Str) => true,
            (TypeExpr::Byte, TypeExpr::Byte) => true,
            (TypeExpr::Bytes, TypeExpr::Bytes) => true,

            // Numeric compatibility: Dec can accept Int
            (TypeExpr::Dec, TypeExpr::Int) => true,

            // Literal type compatibility
            // Two literals match if they have the same value
            (TypeExpr::Literal(expected_lit), TypeExpr::Literal(actual_lit)) => {
                expected_lit == actual_lit
            }

            // Literal types are subtypes of their base types
            // e.g., "apple" is compatible with Str, 42 is compatible with Int
            (TypeExpr::Str, TypeExpr::Literal(LiteralType::Str(_))) => true,
            (TypeExpr::Int, TypeExpr::Literal(LiteralType::Int(_))) => true,
            (TypeExpr::Dec, TypeExpr::Literal(LiteralType::Dec(_))) => true,
            (TypeExpr::Dec, TypeExpr::Literal(LiteralType::Int(_))) => true, // Int literals also compatible with Dec
            (TypeExpr::Bool, TypeExpr::Literal(LiteralType::Bool(_))) => true,
            (TypeExpr::Null, TypeExpr::Literal(LiteralType::Null)) => true,

            // Optional types: Optional<T> accepts T, Null, or another Optional
            // whose inner type is compatible. The "Optional vs Optional" case
            // matters in practice: passing a `Str?` parameter to another `Str?`
            // parameter is the canonical pattern for forwarded nullable args
            // and was previously rejected ("expected Str?, got Str?").
            (TypeExpr::Optional(expected_inner), TypeExpr::Optional(actual_inner)) => {
                self.type_fits(expected_inner, actual_inner)
            }
            // A union fits a `T?` when each member does: `Str | Null` and
            // `"a" | null` are `Str?`s.
            (TypeExpr::Optional(_), TypeExpr::Union(actual_variants)) => actual_variants
                .iter()
                .all(|variant| self.type_fits(expected, variant)),
            // `T | Null` is a `T?`, and flows into a `T` as one does.
            (expected, TypeExpr::Union(_)) if let Some(held) = Self::without_null(actual) => {
                self.type_fits(expected, &held)
            }
            (TypeExpr::Optional(inner), actual) => {
                self.type_fits(inner, actual)
                    || matches!(
                        actual,
                        TypeExpr::Null | TypeExpr::Literal(LiteralType::Null)
                    )
            }
            (expected, TypeExpr::Optional(inner)) => {
                // Anything that already accepts Null can absorb an Optional;
                // otherwise an Optional<T> can flow into a T parameter only
                // when the caller has guaranteed non-nullness elsewhere. We
                // unwrap and check the inner — accepting the call lets us
                // catch real type errors (Optional<Int> into Str) without
                // blocking the common `if-not-null then forward` pattern.
                self.type_fits(expected, inner)
            }

            // Vec compatibility
            (TypeExpr::Vec(expected_elem), TypeExpr::Vec(actual_elem)) => {
                // If expected element is Any, accept any Vec type
                if matches!(**expected_elem, TypeExpr::Any) {
                    return true;
                }
                self.type_fits(expected_elem, actual_elem)
            }

            // Map compatibility
            (TypeExpr::Map(expected_key, expected_val), TypeExpr::Map(actual_key, actual_val)) => {
                // If expected key/value are Any, accept any Map type
                if matches!(**expected_key, TypeExpr::Any)
                    && matches!(**expected_val, TypeExpr::Any)
                {
                    return true;
                }
                self.type_fits(expected_key, actual_key) && self.type_fits(expected_val, actual_val)
            }

            // Known records can flow to Map slots. Field key types are strings,
            // and values are accepted when every known value fits the map's
            // declared value type (Map<Any, Any> accepts all records).
            (TypeExpr::Map(expected_key, expected_val), TypeExpr::Record { fields, .. }) => {
                self.type_fits(expected_key, &TypeExpr::Str)
                    && (matches!(**expected_val, TypeExpr::Any)
                        || fields
                            .values()
                            .all(|field_type| self.type_fits(expected_val, field_type)))
            }
            (TypeExpr::Record { .. }, TypeExpr::Map(k, v))
                if matches!(**k, TypeExpr::Any) && matches!(**v, TypeExpr::Any) =>
            {
                true
            }

            // Struct constraints are structural: a known record satisfies a
            // struct when it provides every declared field with a compatible
            // type. Extra record fields are deliberately preserved elsewhere.
            // A constructed record is its own type, whatever fields it has
            // (the VM's match arms, `is-type` and dispatch test the tag).
            (
                TypeExpr::Named(expected_name),
                TypeExpr::Record {
                    type_name: Some(actual_name),
                    nominal: true,
                    ..
                },
            ) => self.type_names_match(expected_name, actual_name),
            (TypeExpr::Named(expected_name), TypeExpr::Record { fields, open, .. }) => {
                if let Some(type_def) = self.named_type_definition(expected_name)
                    && type_def.is_struct
                {
                    // A `T?` field may be left out: the constructor fills
                    // it with null.
                    type_def.fields.iter().all(|(field_name, expected_type)| {
                        match fields.get(field_name) {
                            Some(actual_type) => self.type_fits(expected_type, actual_type),
                            None => *open || Self::type_admits_null(expected_type),
                        }
                    })
                } else {
                    false
                }
            }
            (
                TypeExpr::Record {
                    fields: expected_fields,
                    ..
                },
                TypeExpr::Record { fields, .. },
            ) => expected_fields.iter().all(|(field_name, expected_type)| {
                fields
                    .get(field_name)
                    .is_some_and(|actual_type| self.type_fits(expected_type, actual_type))
            }),

            // Map literal `{...}` infers as `Map<Any, Any>`. Without further
            // annotation we have no way to verify it satisfies a struct shape
            // like `BoxConf` or `HttpRequestOpts`, so allow the call through —
            // mismatches will surface at runtime when the field accessors fail.
            // The reverse direction (Named → Map<Any, Any>) covers wrappers
            // like `::hot::store/Map` whose declared signature is
            // intentionally a Map but whose inferred type is a Named alias.
            (TypeExpr::Named(_), TypeExpr::Map(k, v))
            | (TypeExpr::Map(k, v), TypeExpr::Named(_))
                if matches!(**k, TypeExpr::Any) && matches!(**v, TypeExpr::Any) =>
            {
                true
            }

            // A constructed record is still a Map of its fields.
            (TypeExpr::Map(expected_key, expected_val), TypeExpr::Named(name))
                if let Some(record) = self
                    .named_type_definition(name)
                    .filter(|declared| declared.is_struct) =>
            {
                self.type_fits(expected_key, &TypeExpr::Str)
                    && record
                        .fields
                        .values()
                        .all(|field_type| self.type_fits(expected_val, field_type))
            }

            // Vec<Any> behaves the same way: an unannotated `[...]` infers as
            // `Vec<Any>` and we should let it flow into Named container types
            // (and vice versa) without complaint.
            // A struct or an enum is never a Vec, though.
            (TypeExpr::Named(name), TypeExpr::Vec(elem))
            | (TypeExpr::Vec(elem), TypeExpr::Named(name))
                if matches!(**elem, TypeExpr::Any) =>
            {
                !self
                    .named_type_definition(name)
                    .is_some_and(|td| td.is_struct || td.is_enum)
            }

            // Literal types are compatible with their underlying primitive.
            // Literal unions (`Fruit = "apple" | "banana"`, `HttpMethod = "GET"
            // | ...`) need to accept any Str/Int value because we can't
            // statically prove what string a variable holds at the call site.
            (TypeExpr::Literal(LiteralType::Str(_)), TypeExpr::Str) => true,
            (TypeExpr::Literal(LiteralType::Int(_)), TypeExpr::Int) => true,
            (TypeExpr::Literal(LiteralType::Dec(_)), TypeExpr::Dec) => true,
            (TypeExpr::Literal(LiteralType::Bool(_)), TypeExpr::Bool) => true,
            (TypeExpr::Literal(LiteralType::Null), TypeExpr::Null) => true,

            // Union types: the actual type is compatible with the expected union
            // if it matches any variant.  Standard subtyping rule.
            //
            // The dual case (actual is itself a union) needs to come FIRST so we
            // can split the actual union and check each variant against the
            // expected. Without this, `Union<Int, Dec>` is not even compatible
            // with itself, because the `(Union, _)` rule below would test
            // `compat(Int, Union<Int, Dec>)` and `compat(Dec, Union<Int, Dec>)`
            // — neither side has a rule for `(non-union, Union(_))`.
            (expected, TypeExpr::Union(actual_variants)) => actual_variants
                .iter()
                .all(|variant| self.type_fits(expected, variant)),

            (TypeExpr::Union(variants), actual) => variants
                .iter()
                .any(|variant| self.type_fits(variant, actual)),

            // Named type "Fn" is compatible with any function type, and a
            // value declared `Fn` with any `Fn<A, R>`: neither says more.
            (TypeExpr::Named(name), TypeExpr::Function(_, _))
            | (TypeExpr::Function(_, _), TypeExpr::Named(name))
                if Self::short_type_name(name) == "Fn" =>
            {
                true
            }

            // Type constructors (`::hot::type/Str`, `::hot::type/Int`, …)
            // double as coercion functions. When we infer one of these as a
            // value (e.g. passing `Str` as the second arg to `map-vals`), it
            // should satisfy a `Fn` parameter the same way a lambda would.
            // A user type's constructor, named as a value, infers as a
            // function (see `constructor_reference_type`); a value *of* a
            // user type is not a function.
            (TypeExpr::Named(name), TypeExpr::Named(actual))
                if Self::short_type_name(name) == "Fn"
                    && (Self::short_type_name(actual) == "Fn"
                        || actual.starts_with("::hot::type/")
                        // A payload variant's type (`E.V`) named bare is its
                        // constructor; a unit variant, or any other value of
                        // an enum, is a value.
                        || self.is_payload_variant(actual)) =>
            {
                true
            }

            // A payload variant named bare is its constructor: a function of
            // its payload that returns the variant.
            (TypeExpr::Function(params, returned), TypeExpr::Named(name))
                if params.len() == 1 && self.is_payload_variant(name) =>
            {
                self.type_fits(returned, actual)
            }

            // Function types - check parameter and return type compatibility
            (
                TypeExpr::Function(expected_params, expected_return),
                TypeExpr::Function(actual_params, actual_return),
            ) => {
                // Check parameter count matches
                if expected_params.len() != actual_params.len() {
                    return false;
                }
                // Check all parameter types are compatible (contravariant - actual can accept broader types)
                let params_compatible = expected_params
                    .iter()
                    .zip(actual_params.iter())
                    .all(|(exp, act)| self.type_fits(act, exp) || self.fits_converted(act, exp));
                // Check return type is compatible (covariant - actual can return narrower type).
                // One declared to return `Int | Dec`, as `abs` is, returns an
                // Int for an Int.
                let return_compatible = self.type_fits(expected_return, actual_return)
                    || (matches!(**actual_return, TypeExpr::Union(_))
                        && self.fits_converted(expected_return, actual_return));
                params_compatible && return_compatible
            }

            // Named types — a constructor like `Xml({...})` infers as
            // `Named("Xml")` (short), while a function annotation like
            // `: ::hot::xml/Xml` lands as `Named("::hot::xml/Xml")` (qualified).
            // They denote the same type, so accept short ↔ qualified matches
            // when one form's tail equals the other.
            // Two qualified names must match in full; only a bare name is
            // compared by its short name (as the VM's `declared_type_matches`).
            // A variant (`::ns/Order.Draft`) is a value of its enum.
            (TypeExpr::Named(expected_name), TypeExpr::Named(actual_name)) => {
                self.type_names_match(expected_name, actual_name)
            }

            // Generic types (simplified - check base type and parameters)
            (
                TypeExpr::Generic(expected_name, expected_params),
                TypeExpr::Generic(actual_name, actual_params),
            ) => {
                expected_name == actual_name
                    && expected_params.len() == actual_params.len()
                    && expected_params
                        .iter()
                        .zip(actual_params.iter())
                        .all(|(exp, act)| self.type_fits(exp, act))
            }

            // Lazy types: lazy T is compatible with T
            (TypeExpr::Lazy(inner), actual) => self.type_fits(inner, actual),
            (expected, TypeExpr::Lazy(inner)) => self.type_fits(expected, inner),

            // Variadic types: ...T is compatible with Vec<T>
            (TypeExpr::Variadic(inner), TypeExpr::Vec(vec_inner)) => {
                self.type_fits(inner, vec_inner)
            }
            (TypeExpr::Vec(vec_inner), TypeExpr::Variadic(inner)) => {
                self.type_fits(vec_inner, inner)
            }

            // Namespace types (always compatible for now)
            (TypeExpr::Namespace(_), TypeExpr::Namespace(_)) => true,

            // Type references (simplified)
            (TypeExpr::TypeRef(expected_ref), TypeExpr::TypeRef(actual_ref)) => {
                expected_ref == actual_ref
            }

            // Constrained types: check the inner type
            (TypeExpr::Newtype(_, inner), actual) => self.type_fits(inner, actual),
            (expected, TypeExpr::Newtype(_, inner)) => self.type_fits(expected, inner),

            // Never type is compatible with nothing (except Any)
            (TypeExpr::Never, _) | (_, TypeExpr::Never) => false,

            // Default: incompatible
            _ => false,
        }
    }

    /// Whether `name` is a variant (`::ns/E.V`) that carries a payload.
    fn is_payload_variant(&self, name: &str) -> bool {
        self.variant_type_parts(name)
            .is_some_and(|(enum_name, variant)| {
                self.named_type_definition(&enum_name)
                    .is_some_and(|td| td.is_enum && td.variant_payloads.contains_key(&variant))
            })
    }

    /// Whether `expected` takes `actual` once its Decs are converted: a
    /// parameter declared `Int` takes a whole Dec as the Int it is, and
    /// whether a Dec is whole shows only at run time.
    fn fits_converted(&self, expected: &TypeExpr, actual: &TypeExpr) -> bool {
        fn converted(ty: &TypeExpr) -> Option<TypeExpr> {
            match ty {
                TypeExpr::Dec | TypeExpr::Literal(LiteralType::Dec(_)) => Some(TypeExpr::Int),
                TypeExpr::Optional(inner) => Some(TypeExpr::Optional(Arc::new(converted(inner)?))),
                TypeExpr::Newtype(_, inner) => converted(inner),
                TypeExpr::Vec(item) => Some(TypeExpr::Vec(Arc::new(converted(item)?))),
                TypeExpr::Map(key, held) => {
                    Some(TypeExpr::Map(key.clone(), Arc::new(converted(held)?)))
                }
                // A Map literal. Fields of a declared type keep their types.
                TypeExpr::Record {
                    fields,
                    open,
                    type_name: None,
                    nominal,
                } => {
                    let mut changed = false;
                    let fields = fields
                        .iter()
                        .map(|(name, ty)| {
                            let held = converted(ty);
                            changed |= held.is_some();
                            (name.clone(), held.unwrap_or_else(|| ty.clone()))
                        })
                        .collect();
                    changed.then(|| TypeExpr::Record {
                        fields: Arc::new(fields),
                        open: *open,
                        type_name: None,
                        nominal: *nominal,
                    })
                }
                TypeExpr::Union(members) => {
                    let found: Vec<Option<TypeExpr>> = members.iter().map(converted).collect();
                    found.iter().any(Option::is_some).then(|| {
                        TypeExpr::Union(
                            members
                                .iter()
                                .zip(found)
                                .map(|(member, found)| found.unwrap_or_else(|| member.clone()))
                                .collect(),
                        )
                    })
                }
                _ => None,
            }
        }
        let converts = |t: &TypeExpr| {
            matches!(
                t.base(),
                TypeExpr::Int | TypeExpr::Vec(_) | TypeExpr::Map(_, _)
            )
        };
        Self::accepts(expected, &converts)
            && converted(actual).is_some_and(|actual| self.type_fits(expected, &actual))
    }

    /// Extract function name from a function call
    fn extract_function_name(&self, fn_call: &FnCall) -> Option<String> {
        match &*fn_call.function {
            Value::Ref(Ref::Var(var_ref)) => Some(var_ref.var.sym.name().to_string()),
            Value::Ref(Ref::Ns(ns_ref)) => {
                // For namespace references, construct the full qualified name
                let ns_str = ns_ref
                    .ns
                    .0
                    .iter()
                    .map(|part| match part {
                        crate::lang::ast::NsPathPart::Sym(sym) => sym.name(),
                    })
                    .collect::<Vec<_>>()
                    .join("::");
                if let Some(function_name) = &ns_ref.function_name {
                    // Function signatures are registered with `/` between namespace
                    // and function name (e.g. `::hot::ctx/get`), matching Hot's
                    // surface syntax. Use the same separator here so lookup hits.
                    Some(format!("::{}/{}", ns_str, function_name))
                } else {
                    Some(format!("::{}", ns_str))
                }
            }
            _ => None,
        }
    }

    /// `impossible-comparison`: `eq` or `ne` between a value of a closed
    /// literal union and a literal outside it, such as a misspelled
    /// `eq(caused-by, "compnay")`, is always false (`ne`: always true).
    /// `null` is left out, as a defensive null check is common.
    fn check_literal_comparison(
        &mut self,
        name: &str,
        fn_call: &FnCall,
        arg_types: &[TypeExpr],
        piped: Option<&TypeExpr>,
    ) {
        let short = name.strip_prefix("::hot::cmp/").unwrap_or(name);
        if !matches!(short, "eq" | "ne") {
            return;
        }
        if name == short && self.context.current_namespace != "::hot::cmp" {
            let local = format!("{}/{}", self.context.current_namespace, short);
            if self.context.get_function_signature(&local).is_some() {
                return;
            }
        }
        // In a pipe the piped value is the first operand: `x |> eq("a")`.
        let (literal, literal_arg, other_type) = if self.in_pipe_flow {
            let (Some(piped), [b], [_]) = (piped, fn_call.args.as_slice(), arg_types) else {
                return;
            };
            if b.spread {
                return;
            }
            match Self::compared_literal(&b.value) {
                Some(lit) => (lit, b, piped),
                _ => return,
            }
        } else {
            let ([a, b], [a_type, b_type]) = (fn_call.args.as_slice(), arg_types) else {
                return;
            };
            // A spread's type is its Vec's, not an operand's.
            if a.spread || b.spread {
                return;
            }
            match (
                Self::compared_literal(&a.value),
                Self::compared_literal(&b.value),
            ) {
                (Some(lit), None) => (lit, a, b_type),
                (None, Some(lit)) => (lit, b, a_type),
                _ => return,
            }
        };
        if literal == LiteralType::Null {
            return;
        }
        let compared = TypeExpr::Literal(literal.clone());
        for variant in self.plain_variants_in(other_type) {
            if self.takes_payload(&compared, &variant.payload) {
                let outcome = if short == "eq" {
                    "always false"
                } else {
                    "always true"
                };
                let message = format!(
                    "`{}` is compared with {literal}, which only its `{}` payload can equal, so \
                     this `{short}` is {outcome}",
                    variant.display, variant.payload
                );
                let location = literal_arg
                    .src
                    .as_ref()
                    .or(fn_call.src.as_ref())
                    .map(|s| self.source_to_error_location(s));
                self.warn_variant_as_payload(&variant, message, location);
            }
        }
        let Some(subject) = self.literal_union_subject(other_type) else {
            return;
        };
        // An Int and a Dec member can be numerically equal. A Dec literal
        // is told from Dec members only by value, which its spelling
        // (`1.0`, `1.00`) doesn't settle; it never equals an Int.
        let numeric_mix = matches!(literal, LiteralType::Int(_) | LiteralType::Dec(_))
            && subject
                .members
                .iter()
                .any(|m| matches!(m, LiteralType::Dec(_)));
        if subject.is_open || subject.members.contains(&literal) || numeric_mix {
            return;
        }
        let location = literal_arg
            .src
            .as_ref()
            .or(fn_call.src.as_ref())
            .map(|s| self.source_to_error_location(s));
        // Argument types are inferred more than once for some calls.
        if self.errors.warnings.iter().any(|w| {
            matches!(w, CompilerError::Constraint { code: "impossible-comparison", location: l, .. } if *l == location)
        }) {
            return;
        }
        // A named union lists its values; an inline one already shows them.
        let shown = if subject.name.starts_with(char::is_uppercase) {
            let known = subject
                .members
                .iter()
                .map(|m| m.to_string())
                .collect::<Vec<_>>()
                .join(" | ");
            format!("`{}` ({known})", subject.name)
        } else {
            format!("`{}`", subject.name)
        };
        let outcome = if short == "eq" {
            "always false"
        } else {
            "always true"
        };
        self.errors.add_warning(CompilerError::Constraint {
            code: "impossible-comparison",
            message: format!(
                "{literal} isn't one of the values of {shown}, so this `{short}` is {outcome}"
            ),
            help: Some("check the spelling".to_string()),
            warning: true,
            location,
        });
    }

    /// Whether a value of type `ty` can't be null, as declared. Anything that
    /// might admit null, such as `Any` or a type this can't resolve, is left
    /// out so neither null warning fires on a guess.
    fn rejects_null(&self, ty: &TypeExpr) -> bool {
        match ty {
            TypeExpr::Str
            | TypeExpr::Int
            | TypeExpr::Dec
            | TypeExpr::Bool
            | TypeExpr::Bytes
            | TypeExpr::Byte
            | TypeExpr::Vec(_)
            | TypeExpr::Map(_, _)
            | TypeExpr::Function(_, _)
            | TypeExpr::Record { .. } => true,
            TypeExpr::Literal(lit) => *lit != LiteralType::Null,
            TypeExpr::Union(members) => members.iter().all(|m| self.rejects_null(m)),
            TypeExpr::Newtype(_, inner) => self.rejects_null(inner),
            // A `Result` parameter takes any value as it is, null included.
            TypeExpr::Named(name) | TypeExpr::Generic(name, _)
                if Self::short_type_name(name) == "Result" =>
            {
                false
            }
            TypeExpr::Named(name) => {
                if let Some(td) = self.literal_union_def(name) {
                    return !td.is_open && !td.literal_members.contains(&LiteralType::Null);
                }
                self.variant_type_parts(name).is_some()
                    || self
                        .named_type_definition(name)
                        .is_some_and(|td| td.is_struct || td.is_enum)
            }
            _ => false,
        }
    }

    /// Whether `name` is the core function `short`, not a local definition
    /// that shadows it. `home` is the namespace defining the core function.
    fn calls_core_function(&self, name: &str, short: &str, home: &str) -> bool {
        if name == short {
            let local = format!("{}/{}", self.context.current_namespace, short);
            return self.context.current_namespace == home
                || self.context.get_function_signature(&local).is_none();
        }
        name.strip_prefix(home)
            .and_then(|rest| rest.strip_prefix('/'))
            == Some(short)
    }

    /// Whether `value` is a call of the core `ok`, which gives no Err.
    fn is_ok_call(&self, value: &Value) -> bool {
        matches!(value, Value::FnCall(call)
        if self.extract_function_name(call).is_some_and(|name| {
            self.calls_core_function(&name, "ok", "::hot::type")
                && !self.context.is_shadowing_local(&name)
        }))
    }

    /// Whether a warning with `code` was already reported at `location`:
    /// argument types are inferred more than once for some calls.
    fn warned_at(&self, code: &str, location: &Option<ErrorLocation>) -> bool {
        self.errors.warnings.iter().any(|w| {
            matches!(w, CompilerError::Constraint { code: c, location: l, .. } if *c == code && l == location)
        })
    }

    /// `null-check-on-non-nullable`: `is-null(x)` or `is-some(x)` on a
    /// parameter declared without `?`. Either the parameter should be
    /// nullable or the check does nothing for a caller following its type.
    fn check_null_check(&mut self, name: &str, fn_call: &FnCall) {
        if self.in_pipe_flow {
            return;
        }
        let Some(check) = ["is-null", "is-some"]
            .into_iter()
            .find(|short| self.calls_core_function(name, short, "::hot::type"))
        else {
            return;
        };
        let [arg] = fn_call.args.as_slice() else {
            return;
        };
        let Value::Ref(Ref::Var(var_ref)) = &arg.value else {
            return;
        };
        if var_ref.var.deep_path.is_some() {
            return;
        }
        let param = var_ref.var.sym.name().to_string();
        let Some(declared) = self.context.get_parameter_type(&param).cloned() else {
            return;
        };
        if !self.rejects_null(&declared) {
            return;
        }
        let location = arg
            .src
            .as_ref()
            .or(fn_call.src.as_ref())
            .map(|s| self.source_to_error_location(s));
        if self.warned_at("null-check-on-non-nullable", &location) {
            return;
        }
        self.errors.add_warning(CompilerError::Constraint {
            code: "null-check-on-non-nullable",
            message: format!(
                "`{check}({param})` checks a parameter declared `{declared}`, which doesn't accept null"
            ),
            help: Some(format!(
                "declare it `{param}: {declared}?` if null is allowed, or remove the check"
            )),
            warning: true,
            location,
        });
    }

    /// `null-for-non-nullable`: a literal `null` argument where every
    /// signature of that arity declares a type without `?`.
    fn check_null_arguments(
        &mut self,
        fn_call: &FnCall,
        signatures: &[FunctionSignature],
        piped_head: Option<&Value>,
    ) {
        let offset = usize::from(self.in_pipe_flow);
        let arity = fn_call.args.len() + offset;
        // A `null` piped in from a pipe's head is the first argument.
        let piped_null = piped_head.filter(|v| matches!(v, Value::Val(Val::Null, _)));
        let args = piped_null
            .map(|v| (0, None, v))
            .into_iter()
            .chain(
                fn_call
                    .args
                    .iter()
                    .enumerate()
                    .map(|(i, arg)| (i + offset, Some(arg), &arg.value)),
            )
            .collect::<Vec<_>>();
        for (position, arg, value) in args {
            // A spread makes the later positions unknown.
            if arg.is_some_and(|a| a.spread) {
                return;
            }
            if !matches!(value, Value::Val(Val::Null, _)) {
                continue;
            }
            let mut declared = None;
            let mut rejected = true;
            for sig in signatures {
                let count = sig.parameter_types.len();
                let fits = if sig.variadic {
                    arity + 1 >= count
                } else {
                    arity == count
                };
                if !fits {
                    continue;
                }
                let param = sig
                    .parameter_types
                    .get(position)
                    .or_else(|| sig.parameter_types.last().filter(|_| sig.variadic));
                let param = match param {
                    Some(TypeExpr::Lazy(inner) | TypeExpr::Variadic(inner)) => Some(&**inner),
                    other => other,
                };
                rejected &= param.is_some_and(|p| self.rejects_null(p));
                declared = declared.or(param);
            }
            let Some(declared) = declared.filter(|_| rejected).map(|d| d.to_string()) else {
                continue;
            };
            let location = arg
                .and_then(|a| a.src.as_ref())
                .or(fn_call.src.as_ref())
                .map(|s| self.source_to_error_location(s));
            if self.warned_at("null-for-non-nullable", &location) {
                continue;
            }
            self.errors.add_warning(CompilerError::Constraint {
                code: "null-for-non-nullable",
                message: format!("`null` passed to a parameter declared `{declared}`"),
                help: Some(format!(
                    "declare the parameter `{declared}?` if null is allowed, or pass a value"
                )),
                warning: true,
                location,
            });
        }
    }

    /// Precise result types for `and`, `or`, `if` and `not`. `and` and `or`
    /// return one of their arguments and `if` one of its branches, so the
    /// result is the union of those types: `Bool` when every one is a
    /// `Bool`. `or` returns an argument before its last only when it is
    /// truthy, so `or(name, "none")` is never null, and `and` only when it
    /// is falsy. `not` always returns a `Bool`. `None` for any other call,
    /// or when a local definition shadows the core one. `piped` is the
    /// first argument in a pipe stage.
    fn logic_result_type(
        &self,
        name: &str,
        fn_call: &FnCall,
        arg_types: &[TypeExpr],
        piped: Option<&TypeExpr>,
    ) -> Option<TypeExpr> {
        let short = ["and", "or", "if", "not"]
            .into_iter()
            .find(|short| self.calls_core_function(name, short, "::hot::bool"))?;
        if short == "not" {
            return Some(TypeExpr::Bool);
        }
        // What a spread passes isn't counted.
        if fn_call.args.iter().any(|arg| arg.spread) {
            return None;
        }
        let mut types: Vec<TypeExpr> = Vec::new();
        if self.in_pipe_flow {
            types.push(piped.cloned().unwrap_or(TypeExpr::Any));
        }
        types.extend(arg_types.iter().cloned());
        if short == "if" {
            let mut types = types.split_off(types.len().min(1));
            if types.len() == 1 {
                types.push(TypeExpr::Null);
            }
            return Some(Self::union_of(types));
        }
        let last = types.pop()?;
        let mut returned: Vec<TypeExpr> = types
            .into_iter()
            .filter_map(|t| Self::part_returned(t, short == "or"))
            .collect();
        returned.push(last);
        Some(Self::union_of(returned))
    }

    /// What `or` returns of an argument that isn't its last (`truthy`), or
    /// `and` of one of its own: the values of `ty` that are truthy, or
    /// falsy. Only `null`, `false` and an Err are falsy. `None` when no
    /// value of `ty` is returned.
    fn part_returned(ty: TypeExpr, truthy: bool) -> Option<TypeExpr> {
        match ty {
            TypeExpr::Null
            | TypeExpr::Literal(LiteralType::Null)
            | TypeExpr::Literal(LiteralType::Bool(false)) => (!truthy).then_some(ty),
            TypeExpr::Optional(inner) => {
                let held = Self::part_returned(Arc::unwrap_or_clone(inner), truthy);
                match held {
                    held if truthy => held,
                    Some(held) => Some(TypeExpr::Optional(Arc::new(held))),
                    None => Some(TypeExpr::Null),
                }
            }
            TypeExpr::Union(members) => {
                let parts: Vec<TypeExpr> = members
                    .iter()
                    .filter_map(|member| Self::part_returned(member.clone(), truthy))
                    .collect();
                (!parts.is_empty()).then(|| Self::union_of(parts))
            }
            TypeExpr::Newtype(_, ref base) if !truthy => {
                Self::part_returned((**base).clone(), false).map(|_| ty)
            }
            TypeExpr::Int
            | TypeExpr::Dec
            | TypeExpr::Str
            | TypeExpr::Bytes
            | TypeExpr::Byte
            | TypeExpr::Vec(_)
            | TypeExpr::Map(_, _)
            | TypeExpr::Function(_, _)
            | TypeExpr::Record { .. }
            | TypeExpr::Literal(_) => truthy.then_some(ty),
            // `Any`, a `Result`, or a name that may be anything.
            _ => Some(ty),
        }
    }

    /// One type for a value that may have any of `types`.
    fn union_of(types: impl IntoIterator<Item = TypeExpr>) -> TypeExpr {
        let mut members: Vec<TypeExpr> = Vec::new();
        for t in types {
            let parts = match t {
                TypeExpr::Union(parts) => parts.to_vec(),
                other => vec![other],
            };
            for part in parts {
                // `Any?` (and a union with `Any` in it) can be any value,
                // so the result can be too: `or(req.body, {})` is not
                // known to be the `{}` record.
                if matches!(&part, TypeExpr::Any)
                    || matches!(&part, TypeExpr::Optional(inner) if **inner == TypeExpr::Any)
                {
                    return TypeExpr::Any;
                }
                if !members.contains(&part) {
                    members.push(part);
                }
            }
        }
        match members.len() {
            0 => TypeExpr::Any,
            1 => members.remove(0),
            _ => TypeExpr::union_from(members),
        }
    }

    fn infer_function_call_type(&mut self, fn_call: &FnCall) -> TypeExpr {
        let piped = self.piped_type.take();
        let piped_head = self.piped_head.take();
        // A variant constructor, `Shape.Circle(...)`, builds that variant.
        self.check_variant_reference(&fn_call.function);
        // `Enum.Variant.callback(x)` calls what the chain reads, not the
        // variant's constructor.
        let reads_past_variant = matches!(
            &*fn_call.function,
            Value::Ref(Ref::Var(var_ref))
                if !matches!(var_ref.var.deep_path, Some(crate::lang::ast::DeepPath::Key(_)))
        );
        if !reads_past_variant && let Some(variant) = self.variant_value_type(&fn_call.function) {
            let arg_types: Vec<TypeExpr> = fn_call
                .args
                .iter()
                .map(|arg| self.infer_argument_type(&arg.value))
                .collect();
            let passed = self.passed_args(fn_call, &arg_types, piped.as_ref(), piped_head.as_ref());
            if let Some((enum_name, variant_name)) = self.variant_constructor_parts(fn_call) {
                self.check_variant_constructor(fn_call, &passed, &enum_name, &variant_name);
            }
            if let [arg] = passed.as_slice()
                && let Some(constructed) = self.constructed_variant_record(&variant, &arg.ty)
            {
                return constructed;
            }
            return variant;
        }
        // Check for type conversion calls like `::hot::type/Str(value)`. These
        // are constructor calls that double as coercion functions; if the
        // source type doesn't have a registered `SourceType -> TargetType`
        // implementation, the call should fail with a `MissingTypeImplementation`
        // error rather than silently coercing.
        //
        // The callee is resolved first, so `Str(x)`, `::t/Str(x)` (through
        // a namespace alias) and `::hot::type/Str(x)` follow one rule.
        if let Some(func_name) = self.conversion_callee(fn_call)
            && let Some(target_type) = func_name.strip_prefix("::hot::type/")
            // Only treat `::hot::type/X` as a coercion when X is actually a
            // registered type. The same namespace also exposes plain helper
            // functions like `is-type` and `is-str` whose names start lowercase
            // — those should fall through to normal function-signature lookup.
            && (Self::is_primitive_type_name(target_type)
                || self.qualified_types.contains_key(&func_name))
        {
            let arg_types: Vec<TypeExpr> = fn_call
                .args
                .iter()
                .map(|arg| self.infer_argument_type(&arg.value))
                .collect();
            // In a pipe the piped value is the one converted: `x |> Int()`.
            let piped_arg = self.in_pipe_flow && piped.is_some();
            let arg_count = fn_call.args.len() + usize::from(piped_arg);
            if arg_count != 1
                && !fn_call.args.iter().any(|arg| arg.spread)
                && !self.is_variadic_conversion(&func_name)
            {
                let shown = Self::short_type_name(target_type);
                self.errors.errors.push(CompilerError::ArityMismatch {
                    func_name: shown.clone(),
                    expected: 1,
                    actual: arg_count,
                    message: format!(
                        "Conversion '{shown}' expects 1 argument, but {arg_count} were provided"
                    ),
                    location: fn_call
                        .src
                        .as_ref()
                        .map(|s| self.source_to_error_location(s)),
                });
            }
            let source_type = if piped_arg {
                self.trusted_piped(piped.as_ref())
                    .cloned()
                    .unwrap_or(TypeExpr::Any)
            } else {
                match (fn_call.args.first(), arg_types.first()) {
                    (Some(first_arg), _) if first_arg.spread => TypeExpr::Any,
                    (Some(_), Some(source_type)) => source_type.clone(),
                    _ => return self.parse_type_annotation(target_type, None),
                }
            };

            // Resolve the source type to a short name we can look up in the
            // implementation registry. For shapes like Vec/Map/Function or an
            // unresolved `Any` we skip the check entirely — there's no
            // meaningful source type to complain about.
            if let Some(source_short) = Self::type_expr_short_name(&source_type) {
                let target_short = Self::short_type_name(target_type);
                // FQN-resolved keys for the registry probe — short names
                // are kept for the diagnostic payload below so users see
                // the form they wrote.
                let ns = self.context.current_namespace.as_str();
                // A qualified source type (`::hot::time/Day`) names its own
                // declaration.
                let source_fqn = match Self::type_expr_name(&source_type) {
                    Some(name) if name.contains('/') => name.to_string(),
                    _ => self.resolve_to_fqn(&source_short, ns),
                };
                // `target_type` here is the suffix after `::hot::type/`, so
                // its FQN is exactly that path. Reusing `resolve_to_fqn`
                // would re-prefix correctly via the primitive branch.
                let target_fqn = format!("::hot::type/{}", target_short);

                // Identity coercion (Str(some_str)) and primitive ↔ primitive
                // coercions are always allowed; the runtime has built-in
                // conversions for every primitive pair without an explicit
                // implementation declaration.
                //
                // Both checks are guarded on `is_primitive_type_expr(&source_type)`
                // rather than `is_primitive_type_name(&source_short)` so a
                // user-declared type whose short name shadows a primitive
                // (e.g. `::myapp/Str type { ... }`) is *not* silently treated
                // as the built-in `Str` — it would still need an explicit
                // `::myapp/Str -> Int` arrow to coerce. The target-side check
                // is name-based because `target_short` always comes from the
                // trusted `::hot::type/...` path suffix here.
                let source_is_primitive = Self::is_primitive_type_expr(&source_type);
                // Every value renders as a `Str`, and a struct is already a
                // `Map`; the runtime converts both without an arrow.
                let always_allowed = (source_is_primitive
                    && (source_short == target_short
                        || Self::is_primitive_type_name(&target_short)))
                    || target_short == "Str"
                    || (target_short == "Map"
                        && self
                            .named_type_definition(&source_fqn)
                            .is_some_and(|td| td.is_struct));

                if !always_allowed && !self.has_implementation(&source_fqn, &target_fqn) {
                    self.errors
                        .errors
                        .push(CompilerError::MissingTypeImplementation {
                            source_type: source_short,
                            target_type: target_short,
                            location: fn_call
                                .src
                                .as_ref()
                                .map(|s| self.source_to_error_location(s)),
                        });
                }
            }

            // Return the target type for successful conversions
            return self.parse_type_annotation(target_type, None);
        }
        // A call of a function read off a value (`tools.abs("x")`) calls
        // that value, not a function the root's name might also name. A
        // variant constructor (`Shape.Circle(...)`) is the one exception.
        if let Some((enum_name, variant)) = self.variant_constructor_parts(fn_call) {
            let arg_types: Vec<TypeExpr> = fn_call
                .args
                .iter()
                .map(|arg| self.infer_argument_type(&arg.value))
                .collect();
            let passed = self.passed_args(fn_call, &arg_types, piped.as_ref(), piped_head.as_ref());
            self.check_variant_constructor(fn_call, &passed, &enum_name, &variant);
            return self
                .qualified_types
                .get(&enum_name)
                .cloned()
                .unwrap_or(TypeExpr::Named(enum_name));
        }
        // So does a call of a call's result (`make-adder(1)(5)`).
        let calls_a_value = match &*fn_call.function {
            Value::Ref(Ref::Var(var_ref)) => var_ref.var.deep_path.is_some(),
            Value::Ref(_) => false,
            _ => true,
        };
        if calls_a_value {
            let _ = self.infer_argument_type(&fn_call.function);
            for arg in &fn_call.args {
                let _ = self.infer_argument_type(&arg.value);
            }
            return TypeExpr::Any;
        }

        // Continue with regular function call type inference
        let function_name = self.extract_function_name(fn_call);

        // A call by the name of a parameter or local calls that local, which
        // shadows any function of the same name (as compiled). Check the
        // arguments and type the result by the local's own function type.
        if let Value::Ref(Ref::Var(var_ref)) = &*fn_call.function
            && self.context.is_shadowing_local(var_ref.var.sym.name())
        {
            for arg in &fn_call.args {
                let _ = self.infer_argument_type(&arg.value);
            }
            self.check_local_function_arity(fn_call, var_ref.var.sym.name());
            return match self.context.get_variable_type(var_ref.var.sym.name()) {
                Some(TypeExpr::Function(_, return_type)) => (**return_type).clone(),
                _ => TypeExpr::Any,
            };
        }

        if let Some(func_name) = function_name {
            // A bare name the namespace binds calls that binding, whatever
            // core function shares the name. Otherwise resolve a leading
            // namespace alias if the call is written as `::alias/fn`.
            // E.g. with `::ctx ::hot::ctx` declared, `::ctx/get` becomes `::hot::ctx/get`.
            let namespace_callee = self.namespace_callee(fn_call);
            let bound_in_namespace = namespace_callee.is_some();
            let resolved_name =
                namespace_callee.or_else(|| self.resolve_aliased_function_name(&func_name));
            let lookup_name = resolved_name.as_deref().unwrap_or(&func_name);
            // Diagnostics name a namespace's binding as the call wrote it.
            let reported_name = if bound_in_namespace {
                func_name.as_str()
            } else {
                lookup_name
            };

            // Deprecation: if the callee was declared `meta { deprecated: ... }`,
            // emit a non-fatal warning at the call site. Surfaced by both
            // `hot check` and the LSP; never fails compilation.
            if let Some((def_name, note)) = self.lookup_deprecated_note(lookup_name) {
                // Skip the deprecated definition's own body referencing
                // itself (e.g. one arity delegating to another). Without this
                // guard the stdlib definition of a deprecated helper like
                // `try-call` flags its own self-call, surfacing a warning that
                // every downstream user would see even though they never wrote
                // the deprecated call.
                let is_self_reference = self.current_def.as_deref() == Some(def_name.as_str());
                if !is_self_reference {
                    let location = fn_call
                        .src
                        .as_ref()
                        .map(|s| self.source_to_error_location(s));
                    self.errors.add_warning(CompilerError::DeprecatedUsage {
                        name: reported_name.to_string(),
                        note,
                        location,
                    });
                }
            }

            // Constructor calls: `TypeName({...})` returns a value of the
            // declared type. The TypeDef registry is keyed by qualified name,
            // so try both the unqualified `lookup_name` (matched by short
            // suffix) and the explicit `current_ns/Name` form so locally
            // declared types resolve without an alias.
            if let Some(t) = self.qualified_types.get(lookup_name).cloned() {
                // Walk arguments for side-effect type-checking, then return
                // the constructed type instead of falling through to the
                // generic function-signature path (which doesn't know about
                // type constructors and would hand back `Any`).
                return self.constructor_call_type(
                    fn_call,
                    lookup_name,
                    t,
                    piped.as_ref(),
                    piped_head.as_ref(),
                );
            }
            let qualified_lookup = format!("{}/{}", self.context.current_namespace, lookup_name);
            if let Some(t) = self.qualified_types.get(&qualified_lookup).cloned() {
                return self.constructor_call_type(
                    fn_call,
                    &qualified_lookup,
                    t,
                    piped.as_ref(),
                    piped_head.as_ref(),
                );
            }

            // Try to find function signature, as the call resolves when run:
            // 1. The function a name bound in this namespace names, and
            //    nothing else: the binding shadows a core function of the
            //    same name at every argument count, so a count it doesn't
            //    declare is an arity error, not a call of the core function
            // 2. The (possibly alias-resolved) qualified name
            // 3. The built-in signature of a bare name that reaches
            //    hot-std's core function
            // 4. The core variable registry (auto-imported
            //    `meta {core: true}` functions defined in another namespace)
            let signatures = if bound_in_namespace || lookup_name.starts_with("::") {
                self.context.function_signatures(lookup_name)
            } else {
                self.core_signatures(lookup_name)
            };

            if let Some(signatures) = signatures {
                // Infer each argument once. Every check below reuses these
                // types: inferring an argument again for each overload, or
                // for the result type of `if`/`and`/`or`, doubles the work
                // at every level of nesting.
                let arg_types = self.infer_call_arguments(fn_call);

                let trusted = self.trusted_piped(piped.as_ref()).cloned();
                self.check_null_arguments(fn_call, &signatures, piped_head.as_ref());
                self.check_variant_arguments(fn_call, &arg_types, piped.as_ref(), &signatures);

                // Choose the overload the VM runs, ranking each as its
                // dispatch does, the piped value included.
                let project_function = lookup_name.rsplit_once('/').is_some_and(|(ns, _)| {
                    !crate::lang::runtime::native_core::is_hot_std_namespace(ns)
                });
                let choice = self.choose_signature(
                    fn_call,
                    &arg_types,
                    trusted.as_ref(),
                    piped_head.as_ref(),
                    &signatures,
                    project_function,
                );
                let unknown_args = arg_types.iter().any(|t| matches!(t, TypeExpr::Any))
                    || (self.in_pipe_flow && trusted.is_none());
                if let Some(declared) = Self::chosen_return_type(&choice, unknown_args) {
                    if choice.ambiguous && project_function {
                        self.warn_ambiguous_overload(fn_call, reported_name);
                    }
                    let nominal = Self::chosen_nominal_return(&choice);
                    // As an argument's type is, the piped one is trusted
                    // here even when imprecise: only literal unions and
                    // variants warn.
                    self.check_literal_comparison(lookup_name, fn_call, &arg_types, piped.as_ref());
                    self.check_null_check(lookup_name, fn_call);
                    if let Some(precise) =
                        self.logic_result_type(lookup_name, fn_call, &arg_types, piped.as_ref())
                    {
                        return precise;
                    }
                    return nominal.unwrap_or(declared);
                }

                // No overload takes the call: report it.
                self.validate_function_call_arguments(
                    fn_call,
                    &arg_types,
                    trusted.as_ref(),
                    piped_head.as_ref(),
                    reported_name,
                    project_function,
                    &signatures,
                );

                // Return first signature's return type as fallback
                if let Some(first_sig) = signatures.first() {
                    return first_sig.return_type.clone();
                }
            } else {
                // Even when we don't know the signature, walk the args so nested
                // function calls inside argument expressions still get type-checked.
                for arg in &fn_call.args {
                    let _ = self.infer_argument_type(&arg.value);
                }
            }
        }

        // Default return type for unknown functions
        TypeExpr::Any
    }

    /// The arguments a constructor call passes, as its checks read them: the
    /// piped value first in a pipe stage (`{id: 1} |> Draft()`), then the
    /// written ones. A piped value whose type can't be trusted is `Any`.
    fn passed_args<'a>(
        &self,
        fn_call: &'a FnCall,
        arg_types: &[TypeExpr],
        piped: Option<&TypeExpr>,
        piped_head: Option<&'a Value>,
    ) -> Vec<PassedArg<'a>> {
        let head = self.in_pipe_flow.then(|| PassedArg {
            value: piped_head,
            ty: self
                .trusted_piped(piped)
                .or(piped.filter(|_| piped_head.is_some()))
                .cloned()
                .unwrap_or(TypeExpr::Any),
            src: None,
        });
        head.into_iter()
            .chain(
                fn_call
                    .args
                    .iter()
                    .zip(arg_types)
                    .map(|(arg, ty)| PassedArg {
                        value: Some(&arg.value),
                        ty: ty.clone(),
                        src: arg.src.as_ref(),
                    }),
            )
            .collect()
    }

    /// `enum-not-callable`: a call of an enum by its own name. No function
    /// of that name exists, so the call halts.
    fn report_enum_call(&mut self, fn_call: &FnCall, type_name: &str) {
        let shown = Self::short_type_name(type_name);
        let mut variants: Vec<String> = self
            .named_type_definition(type_name)
            .map(|td| td.variants.iter().cloned().collect())
            .unwrap_or_default();
        variants.sort();
        let location = fn_call
            .src
            .as_ref()
            .map(|s| self.source_to_error_location(s));
        if self.errors.errors.iter().any(|e| {
            matches!(e, CompilerError::Constraint { code: "enum-not-callable", location: l, .. } if *l == location)
        }) {
            return;
        }
        self.errors.errors.push(CompilerError::Constraint {
            code: "enum-not-callable",
            message: format!("`{shown}` is an enum, so its name can't be called to make a value"),
            help: Some(match variants.first() {
                Some(variant) => format!("name one of its variants, such as `{shown}.{variant}`"),
                None => "name one of its variants".to_string(),
            }),
            warning: false,
            location,
        });
    }

    /// The type a constructor call `TypeName(...)` builds. In a pipe the
    /// piped value is the constructor's first argument: `{id: 1} |> Draft()`.
    fn constructor_call_type(
        &mut self,
        fn_call: &FnCall,
        type_name: &str,
        t: TypeExpr,
        piped: Option<&TypeExpr>,
        piped_head: Option<&Value>,
    ) -> TypeExpr {
        let mut arg_types = Vec::new();
        for arg in &fn_call.args {
            arg_types.push(self.infer_argument_type(&arg.value));
        }
        // Only a variant builds a value of an enum: `Dir("Up")` finds no
        // constructor to run.
        if self.is_enum_without_constructors(type_name) {
            self.report_enum_call(fn_call, type_name);
            return t;
        }
        let passed = self.passed_args(fn_call, &arg_types, piped, piped_head);
        self.check_variant_fields(&t, fn_call, &passed);
        self.check_constructor_arguments(fn_call, &passed, type_name, &t);
        // The first argument and its literal, if it is one: piped in, or
        // written in the call.
        if let [only] = passed.as_slice()
            && let Some(literal) = only.value
        {
            let location = only.src.or(fn_call.src.as_ref()).cloned();
            self.check_declared_type_literal(literal, &only.ty, location, type_name, &t);
        }
        let first_type = if self.in_pipe_flow && !fn_call.args.is_empty() {
            None
        } else {
            passed.first().map(|arg| &arg.ty)
        };
        if let Some(first_arg_type) = first_type
            && matches!(first_arg_type, TypeExpr::Record { nominal: false, .. })
            && self.types_are_compatible(&t, first_arg_type)
        {
            return self.constructed_record(first_arg_type.clone(), &t);
        }
        t
    }

    /// `arity-mismatch` for a call of a function declared in a body, or in
    /// a block at the top of a namespace, that passes a count its one
    /// signature doesn't take, as a call of a top-level function gets. A
    /// piped, spread or named argument leaves the count to the call's own
    /// rules, and so does a call in the function's own body, where its name
    /// isn't bound to it yet.
    fn check_local_function_arity(&mut self, fn_call: &FnCall, name: &str) {
        let Some(&expected) = self.local_fixed_arities.get(name) else {
            return;
        };
        let bound = matches!(
            self.context.get_variable_type(name),
            Some(TypeExpr::Function(params, _)) if params.len() == expected
        );
        let actual = fn_call.args.len();
        if !bound
            || actual == expected
            || self.in_pipe_flow
            || fn_call
                .args
                .iter()
                .any(|arg| arg.spread || arg.name.is_some())
        {
            return;
        }
        let func_name = local_names::written_name(name).to_string();
        self.errors.errors.push(CompilerError::ArityMismatch {
            message: format!(
                "Function '{func_name}' expects {expected} arguments, but {actual} were provided"
            ),
            func_name,
            expected,
            actual,
            location: fn_call
                .src
                .as_ref()
                .map(|s| self.source_to_error_location(s)),
        });
    }

    /// The enum and variant a call like `Shape.Circle(...)` constructs.
    fn variant_constructor_parts(&self, fn_call: &FnCall) -> Option<(String, String)> {
        let (type_name, variant, _) = self.variant_reference_parts(&fn_call.function)?;
        if let Value::Ref(Ref::Var(var_ref)) = &*fn_call.function
            && !matches!(
                var_ref.var.deep_path,
                Some(crate::lang::ast::DeepPath::Key(_))
            )
        {
            return None;
        }
        let (qualified, _) = self.enum_declaration(&type_name)?;
        Some((qualified, variant))
    }

    /// Check a variant constructor call against the variant's payload: a
    /// unit variant takes no argument, and a payload variant one, of its
    /// payload type. A record payload's fields are checked as a record
    /// constructor's are.
    fn check_variant_constructor(
        &mut self,
        fn_call: &FnCall,
        passed: &[PassedArg<'_>],
        enum_name: &str,
        variant: &str,
    ) {
        if fn_call
            .args
            .iter()
            .any(|arg| arg.spread || arg.name.is_some())
        {
            return;
        }
        let Some(declaration) = self.named_type_definition(enum_name) else {
            return;
        };
        if !declaration.variants.contains(variant) {
            // `check_variant_reference` reports an unknown variant.
            return;
        }
        let has_payload = declaration.variant_payloads.contains_key(variant);
        // An arrow-enrolled variant of an open enum may not have its payload
        // recorded.
        if !has_payload && declaration.enum_is_open {
            return;
        }
        let shown = format!("{}.{variant}", Self::short_type_name(enum_name));
        let location = fn_call
            .src
            .as_ref()
            .map(|s| self.source_to_error_location(s));
        let expected_arity = usize::from(has_payload);
        if passed.len() != expected_arity {
            let message = if has_payload {
                format!(
                    "Variant '{shown}' takes 1 argument, its payload, but {} were provided",
                    passed.len()
                )
            } else {
                format!(
                    "Variant '{shown}' has no payload, so it takes no arguments, but {} were \
                     provided",
                    passed.len()
                )
            };
            self.errors.errors.push(CompilerError::ArityMismatch {
                func_name: shown,
                expected: expected_arity,
                actual: passed.len(),
                message,
                location,
            });
            return;
        }
        let (Some(payload), [arg]) = (self.variant_payload_type(enum_name, variant), passed) else {
            return;
        };
        if let Some(fields) = self.known_fields_for_type(&payload)
            && self.is_record_type(&payload)
        {
            self.check_record_argument(fn_call, &shown, &fields, arg);
            return;
        }
        self.check_constructor_value(fn_call, &shown, &payload, arg);
    }

    /// Check a call's arguments against the constructors of the type it
    /// names: its own (`T type fn (...)`) and the default one. A record's
    /// default constructor takes one Map of its fields, and a type over a
    /// built-in one a value of that type. Arity is always checked. A Map
    /// literal argument to a record's default constructor is checked field
    /// by field, a required field it leaves out included.
    fn check_constructor_arguments(
        &mut self,
        fn_call: &FnCall,
        passed: &[PassedArg<'_>],
        type_name: &str,
        t: &TypeExpr,
    ) {
        // Named arguments not yet lowered to a Map are checked by
        // `named_args`.
        if fn_call
            .args
            .iter()
            .any(|arg| arg.spread || arg.name.is_some())
        {
            return;
        }
        let definition = self.named_type_definition(type_name).cloned();
        let is_struct = definition.as_ref().is_some_and(|td| td.is_struct);
        if definition
            .as_ref()
            .is_some_and(|td| td.is_enum || td.is_literal_union)
        {
            return;
        }
        // Only a type over a built-in one has a default constructor whose
        // argument this can tell; an alias of another user type is left to
        // that type's rules.
        let built_in_base = !is_struct && Self::is_built_in(t);
        if !is_struct && !built_in_base && !self.custom_constructors.contains(type_name) {
            return;
        }
        let fields = definition.map(|td| td.fields).unwrap_or_default();
        let shown = Self::short_type_name(type_name);
        let written = passed.len();

        // The constructors declared with the type, read in its namespace.
        let namespace = type_name
            .rsplit_once('/')
            .map_or(self.context.current_namespace.clone(), |(ns, _)| {
                ns.to_string()
            });
        // Inside the type's own custom constructors, a call with one
        // argument is its default constructor. One with any other count
        // calls the constructor beside it that takes as many.
        let own_constructor = written == 1
            && self.constructing_type.as_deref().is_some_and(|building| {
                building == type_name
                    || (!type_name.contains('/') && Self::short_type_name(building) == type_name)
            });
        let mut custom: Vec<FunctionSignature> = self
            .custom_constructor_defs
            .get(type_name)
            .filter(|_| !own_constructor)
            .cloned()
            .unwrap_or_default()
            .iter()
            .map(|def| FunctionSignature {
                return_type: t.clone(),
                parameter_types: def
                    .args
                    .args
                    .iter()
                    .map(|arg| match &arg.type_annotation {
                        Some(annotation) => self.parse_type_annotation_in(annotation, &namespace),
                        None => TypeExpr::Any,
                    })
                    .collect(),
                variadic: def.args.variadic,
                nominal_return: None,
                aliased: Vec::new(),
            })
            .collect();
        // A function named after the type (`Label fn (text: Str)`) is a
        // constructor too.
        if !own_constructor && let Some(sigs) = self.context.get_function_signature(type_name) {
            for sig in sigs {
                if !custom
                    .iter()
                    .any(|known| known.parameter_types == sig.parameter_types)
                {
                    custom.push(sig.clone());
                }
            }
        }
        let required = fields
            .values()
            .filter(|field| !Self::type_admits_null(field))
            .count();
        // Every type's default constructor takes one value, whatever
        // custom constructors it has.
        let default_takes = |count: usize| match count {
            1 => true,
            0 => is_struct && required == 0,
            _ => false,
        };
        let custom_fitting: Vec<&FunctionSignature> = custom
            .iter()
            .filter(|sig| Self::arity_fits(sig, written, false))
            .collect();
        if custom_fitting.is_empty() && !default_takes(written) {
            let mut arities: Vec<String> = custom
                .iter()
                .map(|sig| {
                    let count = sig.parameter_types.len();
                    if sig.variadic {
                        format!("{}+", count.saturating_sub(1))
                    } else {
                        count.to_string()
                    }
                })
                .collect();
            arities.push("1".to_string());
            arities.sort();
            arities.dedup();
            let expected = arities
                .first()
                .and_then(|a| a.trim_end_matches('+').parse().ok())
                .unwrap_or(1);
            let message = format!(
                "Constructor '{shown}' expects {} argument(s), but {written} were provided",
                arities.join(" or ")
            );
            self.errors.errors.push(CompilerError::ArityMismatch {
                func_name: shown,
                expected,
                actual: written,
                message,
                location: fn_call
                    .src
                    .as_ref()
                    .map(|s| self.source_to_error_location(s)),
            });
            return;
        }

        let [arg] = passed else {
            // Several arguments: only a custom constructor takes them.
            self.check_custom_constructor_arguments(fn_call, passed, &shown, &custom_fitting);
            return;
        };
        let actual = &arg.ty;
        // A value an arrow converts to the type: `Dec(measurement)` with
        // `Measurement -> Dec`.
        if self.coercion_available(actual, t) {
            return;
        }
        // A Map goes to a record's default constructor, unless a
        // constructor of its own takes a Map, by the rule the compiler
        // sends it by (`named_args::map_parameter`).
        let is_map = matches!(actual, TypeExpr::Record { .. } | TypeExpr::Map(_, _));
        let custom_takes_map = !own_constructor
            && self
                .custom_constructor_defs
                .get(type_name)
                .is_some_and(|constructors| {
                    constructors
                        .iter()
                        .any(|constructor| super::named_args::map_parameter(constructor).is_some())
                });
        // So does a type declared only by its constructors, whose default
        // constructor takes a Map.
        if is_map && !custom_takes_map && (is_struct || !built_in_base) {
            if is_struct {
                self.check_record_argument(fn_call, &shown, &fields, arg);
            }
            return;
        }
        if !custom_fitting.is_empty() {
            let default_accepts = default_takes(1)
                && (self.types_are_compatible(t, actual) || matches!(actual, TypeExpr::Any));
            if !default_accepts {
                self.check_custom_constructor_arguments(fn_call, passed, &shown, &custom_fitting);
            }
            return;
        }
        if is_struct {
            // A record's default constructor takes a Map of its fields, or
            // a value an arrow converts. Other user types are left to the
            // nominal checks.
            if Self::is_built_in(actual)
                && !matches!(actual, TypeExpr::Map(_, _))
                && !self.coercion_available(actual, t)
            {
                self.report_constructor_mismatch(
                    fn_call,
                    arg,
                    &shown,
                    None,
                    &TypeExpr::Map(Arc::new(TypeExpr::Any), Arc::new(TypeExpr::Any)),
                    actual,
                );
            }
            return;
        }
        // A type over a built-in one: a scalar literal is reported by
        // `check_declared_type_literal`.
        if !arg.value.is_some_and(Self::is_scalar_literal) {
            self.check_constructor_value(fn_call, &shown, t, arg);
        }
    }

    /// Check the arguments of a call that only a type's own constructors of
    /// the call's arity take. Reported when none takes them.
    fn check_custom_constructor_arguments(
        &mut self,
        fn_call: &FnCall,
        passed: &[PassedArg<'_>],
        shown: &str,
        signatures: &[&FunctionSignature],
    ) {
        let mut best: Option<Vec<(usize, TypeExpr, TypeExpr)>> = None;
        for sig in signatures {
            let mut mismatches = Vec::new();
            for (i, arg) in passed.iter().enumerate() {
                let actual = &arg.ty;
                let Some(expected) = Self::parameter_at(sig, i) else {
                    continue;
                };
                let expected = match expected {
                    TypeExpr::Lazy(inner) | TypeExpr::Variadic(inner) => (**inner).clone(),
                    other => other.clone(),
                };
                let fits = self.types_are_compatible(&expected, actual)
                    || arg
                        .value
                        .and_then(Self::literal_type_of_value)
                        .is_some_and(|lit| self.types_are_compatible(&expected, &lit))
                    || self.dec_converts(&expected, actual, arg.value)
                    || self.coercion_available(actual, &expected);
                if !fits {
                    mismatches.push((i, expected, actual.clone()));
                }
            }
            if mismatches.is_empty() {
                return;
            }
            if best.as_ref().is_none_or(|b| mismatches.len() < b.len()) {
                best = Some(mismatches);
            }
        }
        for (i, expected, actual) in best.unwrap_or_default() {
            self.report_constructor_mismatch(fn_call, &passed[i], shown, None, &expected, &actual);
        }
    }

    /// Check a constructor's one argument against the type it takes.
    fn check_constructor_value(
        &mut self,
        fn_call: &FnCall,
        shown: &str,
        expected: &TypeExpr,
        arg: &PassedArg<'_>,
    ) {
        let actual = &arg.ty;
        if !self.field_type_is_certain(expected) {
            return;
        }
        let expected = &Self::erase_collection_items(expected);
        let literal = match arg.value {
            Some(Value::Val(literal, _)) => Some(literal),
            _ => None,
        };
        let fits = self.types_are_compatible(expected, actual)
            || arg
                .value
                .and_then(Self::literal_type_of_value)
                .is_some_and(|lit| self.types_are_compatible(expected, &lit))
            || self.coercion_available(actual, expected)
            || Self::number_converts(expected, actual, literal);
        if !fits {
            self.report_constructor_mismatch(fn_call, arg, shown, None, expected, actual);
        }
    }

    /// `ty` with its collections' item types left out. The runtime converts
    /// a collection's items (an exact `2.0` to an `Int`, a Map's keys to its
    /// key type), so a constructor check only tells the collection itself.
    fn erase_collection_items(ty: &TypeExpr) -> TypeExpr {
        match ty {
            TypeExpr::Vec(_) => TypeExpr::Vec(Arc::new(TypeExpr::Any)),
            TypeExpr::Map(_, _) => TypeExpr::Map(Arc::new(TypeExpr::Any), Arc::new(TypeExpr::Any)),
            TypeExpr::Optional(inner) => {
                TypeExpr::Optional(Arc::new(Self::erase_collection_items(inner)))
            }
            TypeExpr::Union(members) => {
                TypeExpr::Union(members.iter().map(Self::erase_collection_items).collect())
            }
            TypeExpr::Newtype(name, base) => {
                TypeExpr::Newtype(name.clone(), Arc::new(Self::erase_collection_items(base)))
            }
            other => other.clone(),
        }
    }

    /// Whether a field of type `ty` takes only the values its type says. A
    /// record with constructors of its own (`PlainDate` parses a `Str`)
    /// takes what they take, which is left to the runtime.
    fn field_type_is_certain(&self, ty: &TypeExpr) -> bool {
        match ty {
            TypeExpr::Named(name) => {
                if !self.is_record_type(ty) {
                    return false;
                }
                // Its constructors are declared under its qualified name. A
                // name that resolves to no declaration is left uncertain.
                self.declared_type_fqn(name).is_some_and(|qualified| {
                    !self.custom_constructors.contains(&qualified)
                        && !self.context.functions.contains_key(&qualified)
                })
            }
            TypeExpr::Optional(inner) => self.field_type_is_certain(inner),
            // Checked as a bare collection (`erase_collection_items`).
            TypeExpr::Vec(_) | TypeExpr::Map(_, _) => true,
            // So does a newtype with constructors of its own
            // (`Label type fn (n: Int): Label`).
            TypeExpr::Newtype(name, base) => {
                !self.custom_constructors.contains(&**name)
                    && !self.context.functions.contains_key(&**name)
                    && self.field_type_is_certain(base)
            }
            TypeExpr::Union(members) => members.iter().all(|m| self.field_type_is_certain(m)),
            TypeExpr::Null | TypeExpr::Literal(LiteralType::Null) => true,
            other => Self::is_built_in(other),
        }
    }

    /// Check the Map a record's default constructor is given against the
    /// record's declared `fields`. A Map literal's literal entries are
    /// checked, and every required field it leaves out is reported. A known
    /// record given by name has its known fields checked.
    fn check_record_argument(
        &mut self,
        fn_call: &FnCall,
        shown: &str,
        fields: &AHashMap<String, TypeExpr>,
        arg: &PassedArg<'_>,
    ) {
        let actual = &arg.ty;
        let literal_entries = match arg.value {
            Some(Value::Val(Val::Map(entries), _)) => Some(entries),
            _ => None,
        };
        let TypeExpr::Record { fields: given, .. } = actual else {
            return;
        };
        let mut names: Vec<&String> = fields.keys().collect();
        names.sort();
        let mut missing = Vec::new();
        for name in names {
            let expected = &fields[name];
            let Some(given_type) = given.get(name) else {
                if literal_entries.is_some() && !Self::type_admits_null(expected) {
                    missing.push(name.clone());
                }
                continue;
            };
            // A variant built in the literal (`{n: E.A(5)}`) is that
            // variant, though the literal's own type leaves it out.
            let boxed_variant = literal_entries
                .and_then(|entries| entries.get(&Val::from(name.as_str())))
                .and_then(|value| self.boxed_variant_type(value));
            let given_type = boxed_variant.as_ref().unwrap_or(given_type);
            // A literal entry's type is exact; another entry's is known
            // only outside a body.
            let literal = literal_entries.and_then(|entries| {
                entries
                    .get(&Val::from(name.as_str()))
                    .filter(|value| !matches!(value, Val::Box(_)))
            });
            if literal.is_none()
                && boxed_variant.is_none()
                && self.in_fn_body > 0
                && !self.is_definite_argument(None, given_type)
            {
                continue;
            }
            // A literal union or a refinement checks its literals in
            // `constraint_checks`.
            if !self.field_type_is_certain(expected) {
                continue;
            }
            let expected = &Self::erase_collection_items(expected);
            let precise = match literal {
                Some(val @ (Val::Str(_) | Val::Int(_) | Val::Bool(_))) => {
                    Self::literal_type_of_value(&Value::Val(val.clone(), None))
                        .unwrap_or_else(|| given_type.clone())
                }
                _ => given_type.clone(),
            };
            let fits = self.types_are_compatible(expected, &precise)
                || self.types_are_compatible(expected, given_type)
                || self.coercion_available(given_type, expected)
                || Self::number_converts(expected, given_type, literal)
                // The constructor builds the record a variant holds.
                || self.variant_reads_through_to(expected, given_type);
            if !fits {
                self.report_constructor_mismatch(
                    fn_call,
                    arg,
                    shown,
                    Some(name),
                    expected,
                    given_type,
                );
            }
        }
        if missing.is_empty() {
            return;
        }
        let list = missing
            .iter()
            .map(|name| format!("`{name}`"))
            .collect::<Vec<_>>()
            .join(", ");
        let location = fn_call
            .src
            .as_ref()
            .map(|s| self.source_to_error_location(s));
        if self.errors.errors.iter().any(|e| {
            matches!(e, CompilerError::Constraint { code: "missing-field", location: l, .. } if *l == location)
        }) {
            return;
        }
        self.errors.errors.push(CompilerError::Constraint {
            code: "missing-field",
            message: format!(
                "`{shown}` requires {} {list}, which this Map leaves out",
                if missing.len() == 1 {
                    "field"
                } else {
                    "fields"
                }
            ),
            help: Some("add the field, or declare it optional with `?`".to_string()),
            warning: false,
            location,
        });
    }

    /// The variant a Map or Vec literal entry constructs, `E.A(5)`, read
    /// off the call without inferring it again.
    fn boxed_variant_type(&self, value: &Val) -> Option<TypeExpr> {
        let Val::Box(boxed) = value else {
            return None;
        };
        let any = boxed.as_any();
        let call = any.downcast_ref::<FnCall>().or_else(|| {
            match any.downcast_ref::<crate::lang::ast::AstNode>() {
                Some(crate::lang::ast::AstNode(Value::FnCall(call))) => Some(call),
                _ => None,
            }
        })?;
        self.variant_value_type(&call.function)
    }

    /// `TypeMismatch` for a constructor argument, or one field of it.
    fn report_constructor_mismatch(
        &mut self,
        fn_call: &FnCall,
        arg: &PassedArg<'_>,
        shown: &str,
        field: Option<&str>,
        expected: &TypeExpr,
        actual: &TypeExpr,
    ) {
        let position = arg.src.or(fn_call.src.as_ref());
        let location = position.map(|s| self.source_to_error_location(s));
        // Inside a body only a literal's type is trusted (see `in_fn_body`).
        if field.is_none() && self.in_fn_body > 0 && !self.is_definite_argument(arg.value, actual) {
            return;
        }
        let what = match field {
            Some(field) => format!("constructor of '{shown}' field `{field}`"),
            None => format!("constructor of '{shown}'"),
        };
        let message = format!("Type mismatch in {what}: expected {expected}, got {actual}");
        if self.errors.errors.iter().any(|e| {
            matches!(e, CompilerError::TypeMismatch { message: m, location: l, .. }
                if *m == message && *l == location)
        }) {
            return;
        }
        self.errors.errors.push(CompilerError::TypeMismatch {
            expected: expected.to_string(),
            actual: actual.to_string(),
            var_name: field.map(str::to_string),
            message,
            location,
        });
    }

    /// The qualified name a call reaches when it may be a conversion
    /// (`::hot::type/Str`): a qualified name through any namespace alias,
    /// or a bare name of a core type that nothing in scope rebinds.
    fn conversion_callee(&self, fn_call: &FnCall) -> Option<String> {
        let func_name = self.extract_function_name(fn_call)?;
        if func_name.starts_with("::") {
            return Some(
                self.resolve_aliased_function_name(&func_name)
                    .unwrap_or(func_name),
            );
        }
        let Value::Ref(Ref::Var(var_ref)) = &*fn_call.function else {
            return None;
        };
        if var_ref.var.deep_path.is_some()
            || self.context.is_shadowing_local(&func_name)
            || self.namespace_callee(fn_call).is_some()
        {
            return None;
        }
        self.core_types
            .get(&func_name)
            .filter(|qualified| qualified.starts_with("::hot::type/"))
            .cloned()
    }

    /// Whether a `::hot::type` conversion takes any number of values, as
    /// `Vec(1, 2, 3)` does.
    fn is_variadic_conversion(&self, qualified: &str) -> bool {
        self.custom_constructor_defs
            .get(qualified)
            .is_some_and(|defs| {
                defs.iter()
                    .any(|def| def.args.variadic || def.args.args.len() != 1)
            })
    }

    /// Report a scalar literal that the constructor of a type declared over a
    /// built-in one refuses: `Meters("x")` for `Meters type Int`. A number
    /// it converts isn't reported, and neither is an argument a declared
    /// constructor may take.
    fn check_declared_type_literal(
        &mut self,
        literal: &Value,
        actual: &TypeExpr,
        src: Option<Source>,
        type_name: &str,
        declared: &TypeExpr,
    ) {
        // A function named after the type (`Meters fn (s: Str)`) is a
        // constructor too, as `check_constructor_arguments` reads it.
        if !Self::is_scalar_literal(literal)
            || self.custom_constructors.contains(type_name)
            || self.context.get_function_signature(type_name).is_some()
        {
            return;
        }
        let expected = match declared {
            TypeExpr::Named(name) => self.try_resolve_builtin_type(name),
            other => Some(other.clone()),
        };
        let Some(expected) = expected.filter(Self::is_built_in) else {
            return;
        };
        let number = match literal {
            Value::Val(number, _) => Some(number),
            _ => None,
        };
        if self.types_are_compatible(&expected, actual)
            || Self::number_converts(&expected, actual, number)
        {
            return;
        }
        self.errors.errors.push(CompilerError::TypeMismatch {
            expected: format!("{}", expected),
            actual: format!("{}", actual),
            var_name: None,
            message: format!(
                "Type mismatch in constructor of '{}': expected {}, got {}",
                Self::short_type_name(type_name),
                expected,
                actual
            ),
            location: src
                .as_ref()
                .map(|s| self.source_to_error_location(s))
                .or_else(|| self.create_error_location_for_function_call(type_name)),
        });
    }

    fn is_built_in(type_expr: &TypeExpr) -> bool {
        match type_expr {
            TypeExpr::Int
            | TypeExpr::Dec
            | TypeExpr::Str
            | TypeExpr::Bool
            | TypeExpr::Bytes
            | TypeExpr::Vec(_)
            | TypeExpr::Map(_, _) => true,
            TypeExpr::Optional(inner) | TypeExpr::Newtype(_, inner) => Self::is_built_in(inner),
            TypeExpr::Union(members) => members.iter().all(Self::is_built_in),
            _ => false,
        }
    }

    /// Whether `type_expr`, or a member of it, satisfies `test`.
    fn accepts(type_expr: &TypeExpr, test: &dyn Fn(&TypeExpr) -> bool) -> bool {
        match type_expr {
            TypeExpr::Optional(inner) | TypeExpr::Newtype(_, inner) => Self::accepts(inner, test),
            TypeExpr::Union(members) => members.iter().any(|m| Self::accepts(m, test)),
            other => test(other),
        }
    }

    /// Infer the type of a call's argument. An argument is never itself a
    /// pipe stage, so a call written in one counts only its own arguments.
    fn infer_argument_type(&mut self, arg: &Value) -> TypeExpr {
        let saved_pipe = std::mem::replace(&mut self.in_pipe_flow, false);
        let arg_type = self.infer_value_type(arg);
        self.in_pipe_flow = saved_pipe;
        // A type's name passed as a value is its constructor.
        let written = match arg {
            Value::Ref(Ref::Var(var_ref))
                if var_ref.var.deep_path.is_none()
                    && !self.context.is_shadowing_local(var_ref.var.sym.name()) =>
            {
                Some(var_ref.var.sym.name())
            }
            Value::Ref(Ref::Ns(ns_ref)) => ns_ref
                .function_name
                .as_deref()
                .filter(|name| !name.contains('.')),
            _ => None,
        };
        written
            .and_then(|name| self.constructor_reference_type(name, &arg_type))
            .unwrap_or(arg_type)
    }

    /// The qualified name of what a call by bare name reaches when the
    /// current namespace binds that name: its own function, or through its
    /// var imports (`plus ::lib/add`) the function or type they name. The
    /// binding is what the call runs, whatever it passes and wherever in
    /// the namespace the binding is written, so a core function of the same
    /// name has no say in it. `None` when the namespace declares no such
    /// name.
    fn namespace_callee(&self, fn_call: &FnCall) -> Option<String> {
        let Value::Ref(Ref::Var(var_ref)) = &*fn_call.function else {
            return None;
        };
        if var_ref.var.deep_path.is_some() {
            return None;
        }
        let namespace = &self.context.current_namespace;
        let name = var_ref.var.sym.name();
        let mut qualified = String::with_capacity(namespace.len() + 1 + name.len());
        qualified.push_str(namespace);
        qualified.push('/');
        qualified.push_str(name);
        if !self.qualified_variables.contains_key(&qualified)
            && self.context.get_function_signature(&qualified).is_none()
        {
            return None;
        }
        // The bound guards against an import cycle.
        for _ in 0..16 {
            match self.declared_functions.get(&qualified) {
                Some(DeclaredFunction::Import(target)) => qualified.clone_from(target),
                _ => break,
            }
        }
        Some(qualified)
    }

    /// The signatures of the core function a bare `name` reaches: hot-std's
    /// built-in one, else those of every namespace that exports `name` as
    /// a core function. The runtime dispatches dynamically across these
    /// aliases (e.g. `length` lives in both `::hot::coll` and
    /// `::hot::str`), so the type checker accepts the call when ANY
    /// available signature matches.
    fn core_signatures(&self, name: &str) -> Option<Arc<Vec<FunctionSignature>>> {
        if !self.project_declares_core(name)
            && let Some(built_in) = self.context.function_signatures(name)
        {
            return Some(built_in);
        }
        let qualifieds = self.core_variables.get(name)?;
        let combined: Vec<FunctionSignature> = qualifieds
            .iter()
            .filter_map(|qualified| self.context.get_function_signature(qualified))
            .flatten()
            .cloned()
            .collect();
        (!combined.is_empty()).then(|| Arc::new(combined))
    }

    /// Whether a project declares a core function `name` of its own. Every
    /// bare call then reaches that function rather than hot-std's (see
    /// `NativeCoreShadows`), so hot-std's built-in signature doesn't apply.
    fn project_declares_core(&self, name: &str) -> bool {
        self.core_variables.get(name).is_some_and(|qualifieds| {
            qualifieds.iter().any(|qualified| {
                let namespace = qualified.rsplit_once('/').map_or("", |(ns, _)| ns);
                !crate::lang::runtime::native_core::is_hot_std_namespace(namespace)
            })
        })
    }

    /// If `func_name` begins with a namespace alias declared in the current namespace
    /// (e.g. `::ctx/get` where `::ctx ::hot::ctx` is in scope), return the canonical
    /// form (`::hot::ctx/get`). Returns None when no alias applies.
    fn resolve_aliased_function_name(&self, func_name: &str) -> Option<String> {
        if !func_name.starts_with("::") {
            return None;
        }
        let slash = func_name.find('/')?;
        let ns_part = &func_name[..slash];
        let fn_part = &func_name[slash + 1..];
        let canonical = self.context.resolve_alias(ns_part)?;
        Some(format!("{}/{}", canonical, fn_part))
    }

    /// Infer the type of a function definition.
    ///
    /// Walks each arity's body so that calls inside the body are type-checked
    /// (arity, alias resolution, argument inference). Parameters are pushed into
    /// the variable context for the duration of body inference and restored on exit
    /// — a poor-man's lexical scope sufficient for shadowed parameter names.
    fn infer_function_definition_type(&mut self, fn_defs: &[crate::lang::ast::FnDef]) -> TypeExpr {
        if fn_defs.is_empty() {
            return TypeExpr::Any;
        }

        let mut first_param_types: Option<Vec<TypeExpr>> = None;
        let mut first_return_type: Option<TypeExpr> = None;
        // A function defined inside a body is reported by its own name,
        // not the enclosing definition's.
        let nested_name = self.nested_fn_name.take();
        let nested = self.in_fn_body > 0;

        for fn_def in fn_defs {
            // Extract parameter types from type annotations.
            let mut parameter_types = Vec::new();

            // Push a fresh lexical scope for this arity's body. Parameters
            // (and any vars introduced by the body) live in this scope and
            // are dropped on exit, so they don't leak into sibling arities or
            // surrounding code.
            self.context.push_scope();

            for arg in &fn_def.args.args {
                let param_type = if let Some(type_annotation) = &arg.type_annotation {
                    let src = arg.var.src.clone().or_else(|| self.current_def_src.clone());
                    self.parse_type_annotation(type_annotation, src.as_ref())
                } else {
                    TypeExpr::Any
                };
                parameter_types.push(param_type.clone());

                let name = arg.var.sym.name().to_string();
                if arg.lazy {
                    self.context.mark_lazy_param(&name);
                }
                let param_type = Self::bound_parameter_type(&fn_def.args, arg, param_type);
                self.context.add_parameter(name, param_type);
            }

            // The return annotation is read below from inside the body,
            // where unresolved names aren't reported.
            if let Some(ret_ann) = &fn_def.return_type {
                self.warn_unresolved_type_names(ret_ann);
            }

            // Walk the body for type-checking side effects (arity, alias resolution,
            // nested call validation). The body's inferred type would be the return
            // type, but we don't propagate it: the inference plumbing for return
            // types is incomplete and would produce noisy false positives, so we
            // continue to report Any for the function's return type as the
            // pre-walk implementation did.
            //
            // Clear `in_pipe_flow` while inside the body — pipe context only applies
            // to the immediate pipe-stage call, never to a nested fn/lambda body.
            self.in_fn_body += 1;
            let saved_pipe = self.in_pipe_flow;
            self.in_pipe_flow = false;

            let body_type = self.infer_fn_body(fn_def, &parameter_types);

            // Declared return types get the same definite-mismatch warning
            // as binding annotations. Body inference is weak for anything
            // ending in a call (Any), which `warn_annotation_mismatch`
            // skips, so this only fires on statically certain bodies.
            if let Some(ret_ann) = &fn_def.return_type {
                // Unresolved names were reported above, as warnings.
                let constraint = self.parse_type_annotation_quiet(ret_ann);
                let def_name = if nested {
                    nested_name
                        .as_ref()
                        .map(|(name, _)| name.clone())
                        .unwrap_or_else(|| "anonymous function".to_string())
                } else {
                    self.current_def
                        .clone()
                        .unwrap_or_else(|| "function".to_string())
                };
                let src = fn_def
                    .args
                    .args
                    .first()
                    .and_then(|a| a.var.src.clone())
                    .or_else(|| nested_name.as_ref().and_then(|(_, src)| src.clone()))
                    .or_else(|| self.current_def_src.clone());
                self.warn_annotation_mismatch(
                    &def_name,
                    ret_ann,
                    &constraint,
                    &body_type,
                    Some(&fn_def.body),
                    src.as_ref(),
                );
                self.check_variant_result("returned as", &constraint, &body_type, src.as_ref());
            }

            self.in_pipe_flow = saved_pipe;
            self.in_fn_body -= 1;

            self.context.pop_scope();

            let return_type = TypeExpr::Any;

            if first_param_types.is_none() {
                first_param_types = Some(parameter_types);
                first_return_type = Some(return_type);
            }
        }

        // A function of several arities isn't any one of them: it is a
        // plain `Fn`, which a `Fn<...>` parameter takes.
        if fn_defs.len() > 1 {
            return self.parse_type_annotation_quiet("Fn");
        }
        TypeExpr::Function(
            first_param_types.unwrap_or_default().into(),
            Arc::new(first_return_type.unwrap_or(TypeExpr::Any)),
        )
    }

    /// Walk a function body whose parameters are already bound.
    ///
    /// A `fn match` / `fn match-all` body matches the function's first
    /// parameter. Its name and type are pushed as the match subject, so the
    /// arm walk narrows the name per arm (`infer_flow_arm_bodies`) and a
    /// `fn match` enforces exhaustiveness against its enum or literal union.
    fn infer_fn_body(&mut self, fn_def: &FnDef, parameter_types: &[TypeExpr]) -> TypeExpr {
        let is_match_body = matches!(
            &fn_def.body,
            Value::Flow(f) if matches!(
                f.flow_type,
                FlowType::Match
                    | FlowType::MatchShort
                    | FlowType::MatchAll
                    | FlowType::MatchAllShort
            )
        );
        if !is_match_body {
            return self.infer_value_type(&fn_def.body);
        }
        self.match_subject_stack.push(FnMatchSubject {
            name: fn_def
                .args
                .args
                .first()
                .map(|a| a.var.sym.name().to_string()),
            ty: parameter_types.first().cloned(),
        });
        let body_type = self.infer_value_type(&fn_def.body);
        self.match_subject_stack.pop();
        body_type
    }

    /// Process a type implementation and validate it
    ///
    /// Type implementations like `Nanosecond -> Int fn(nanosecond) { ... }` have their
    /// function argument and return types filled in by the parser from source_type and target_type.
    /// This function validates the types and adds parameters to the context for body type-checking.
    fn process_type_implementation(
        &mut self,
        type_impl: &crate::lang::ast::TypeImplementation,
    ) -> TypeExpr {
        // One declared inside a body has to move out of it, and may name types
        // of the body that nothing outside it knows.
        if self.is_nested_arrow(type_impl) {
            return TypeExpr::Any;
        }
        let source_type = &type_impl.source_type;
        let target_type = &type_impl.target_type;

        // Parse the expected types from the implementation declaration
        let expected_source_type = self.parse_type_annotation(source_type, None);
        let expected_return_type = self.parse_type_annotation(target_type, None);

        // Extract the function definitions from the implementation. The
        // parser has already filled in inferred types from
        // source_type/target_type. Every arity is checked the same way.
        if let Value::Fn(fn_defs) = &type_impl.implementation
            && !fn_defs.is_empty()
        {
            let mut first_type = None;
            for fn_def in fn_defs {
                let fn_type = self.check_implementation_arity(
                    type_impl,
                    fn_def,
                    &expected_source_type,
                    &expected_return_type,
                );
                first_type.get_or_insert(fn_type);
            }
            return first_type.unwrap_or(TypeExpr::Any);
        }

        // Fallback for non-function implementations
        self.infer_value_type(&type_impl.implementation)
    }

    /// Check one arity of an arrow implementation: its first parameter
    /// against the source type, and its declared return type and its body
    /// against the target type. The parameters are bound in a scope of
    /// their own, as a function's are, so they don't leak into the code
    /// around the arrow.
    fn check_implementation_arity(
        &mut self,
        type_impl: &crate::lang::ast::TypeImplementation,
        fn_def: &FnDef,
        expected_source_type: &TypeExpr,
        expected_return_type: &TypeExpr,
    ) -> TypeExpr {
        let source_type = &type_impl.source_type;
        let target_type = &type_impl.target_type;
        // Best-effort source location for InvalidImplementation diagnostics:
        // the first parameter's var span typically falls within the
        // `Source -> Target fn (param) { ... }` declaration, so editors
        // can highlight the problematic implementation.
        let impl_location = fn_def
            .args
            .args
            .first()
            .and_then(|a| a.var.src.as_ref())
            .map(|s| self.source_to_error_location(s))
            .or_else(|| {
                type_impl
                    .src
                    .as_ref()
                    .map(|s| self.source_to_error_location(s))
            });

        self.context.push_scope();
        self.in_fn_body += 1;
        let saved_pipe = std::mem::replace(&mut self.in_pipe_flow, false);

        // Build parameter types from annotations (now always present due to parser inference)
        let mut parameter_types = Vec::new();
        for (i, arg) in fn_def.args.args.iter().enumerate() {
            let param_type = if let Some(type_annotation) = &arg.type_annotation {
                let src = arg.var.src.clone().or_else(|| self.current_def_src.clone());
                let declared_type = self.parse_type_annotation(type_annotation, src.as_ref());

                // For the first argument, validate it's compatible with source_type
                if i == 0 && !self.types_are_compatible(&declared_type, expected_source_type) {
                    let arg_location = arg
                        .var
                        .src
                        .as_ref()
                        .map(|s| self.source_to_error_location(s))
                        .or_else(|| impl_location.clone());
                    self.errors.errors.push(CompilerError::InvalidImplementation {
                        source_type: source_type.clone(),
                        target_type: target_type.clone(),
                        reason: format!(
                            "Implementation parameter type {} is not compatible with source type {}",
                            declared_type, expected_source_type
                        ),
                        location: arg_location,
                    });
                }
                declared_type
            } else {
                TypeExpr::Any
            };

            let var_name = arg.var.sym.name().to_string();
            if arg.lazy {
                self.context.mark_lazy_param(&var_name);
            }
            self.context.add_parameter(var_name, param_type.clone());
            parameter_types.push(param_type);
        }

        // Get the return type from annotation (now always present due to parser inference)
        let declared_return_type = if let Some(return_type_annotation) = &fn_def.return_type {
            let declared = self.parse_type_annotation(return_type_annotation, None);

            // Validate declared return type matches target_type
            if !self.types_are_compatible(&declared, expected_return_type) {
                self.errors
                    .errors
                    .push(CompilerError::InvalidImplementation {
                        source_type: source_type.clone(),
                        target_type: target_type.clone(),
                        reason: format!(
                            "Implementation declares return type {}, but should return {}",
                            declared, expected_return_type
                        ),
                        location: impl_location.clone(),
                    });
            }
            declared
        } else {
            expected_return_type.clone()
        };

        // Type-check the function body. What it returns is what the arrow
        // converts to, so it must fit the target, whatever the arity
        // declares (`: Any` doesn't widen the target).
        let body_type = self.infer_fn_body(fn_def, &parameter_types);
        for expected in [&declared_return_type, expected_return_type] {
            if !self.types_are_compatible(expected, &body_type) {
                self.errors
                    .errors
                    .push(CompilerError::InvalidImplementation {
                        source_type: source_type.clone(),
                        target_type: target_type.clone(),
                        reason: format!(
                            "Implementation body returns {}, but should return {}",
                            body_type, expected
                        ),
                        location: impl_location.clone(),
                    });
                break;
            }
        }

        self.in_pipe_flow = saved_pipe;
        self.in_fn_body -= 1;
        self.context.pop_scope();

        TypeExpr::Function(parameter_types.into(), Arc::new(declared_return_type))
    }

    /// Process a type definition and validate generic parameters.
    ///
    /// Looks for references to undeclared generic type parameters (single
    /// uppercase letters like `T`) in:
    ///   - struct field type annotations,
    ///   - constructor function parameter annotations.
    ///
    /// Hot doesn't yet support generic type parameters on struct definitions,
    /// so any reference to one is an error. Once `TypeDef` carries declared
    /// generics, the heuristic in `is_undeclared_generic_type` should consult
    /// that list rather than treating every single-uppercase name as undeclared.
    fn process_type_definition(&mut self, type_def: &crate::lang::ast::TypeDef) -> TypeExpr {
        let type_name = type_def.name.name().to_string();

        // Validate inline struct fields (e.g. `Foo type { value: T }`).
        if let Some(fields) = &type_def.fields {
            for field in fields {
                if self.is_undeclared_generic_type(&field.type_annotation) {
                    self.errors.errors.push(CompilerError::InvalidGenericArity {
                        type_name: type_name.clone(),
                        expected: 0,
                        actual: 1,
                        location: self.create_error_location_for_type(&type_name),
                    });
                } else {
                    self.warn_unresolved_type_names(&field.type_annotation);
                }
            }
        }
        for payload in type_def
            .variants
            .iter()
            .flatten()
            .filter_map(|variant| variant.type_ref.as_ref())
        {
            self.warn_unresolved_type_names(payload);
        }

        // Validate constructor function signatures (e.g. `Foo type fn (x: T) {...}`).
        if let Some(constructor_functions) = &type_def.constructor_functions {
            for constructor in constructor_functions {
                for arg in &constructor.args.args {
                    if let Some(type_annotation) = &arg.type_annotation
                        && self.is_undeclared_generic_type(type_annotation)
                    {
                        self.errors.errors.push(CompilerError::InvalidGenericArity {
                            type_name: type_name.clone(),
                            expected: 0,
                            actual: 1,
                            location: self.create_error_location_for_type(&type_name),
                        });
                    }
                }
            }
        }

        if let Some(constructors) = &type_def.constructor_functions {
            self.check_constructor_bodies(&type_name, constructors);
        }

        // Capture enum metadata so `match` exhaustiveness can be enforced.
        // The pre-pass may have already registered this enum (and even
        // enrolled open-enum variants from arrow declarations); merging
        // here preserves those.
        let ns_for_enum = self.context.current_namespace.clone();
        // No `Var.src` available at this call site (the pre-pass already
        // produced a located diagnostic if applicable, so passing `None`
        // here just avoids duplicating the error).
        // The pre-pass registered this declaration already and reported its
        // openness problems, with their location.
        let errors = self.errors.errors.len();
        self.register_enum_metadata(&type_name, &ns_for_enum, type_def, None);
        let mut index = errors;
        while index < self.errors.errors.len() {
            if matches!(
                self.errors.errors[index],
                CompilerError::OpenLiteralUnionMismatch { .. }
            ) {
                self.errors.errors.remove(index);
            } else {
                index += 1;
            }
        }

        TypeExpr::Named(type_name)
    }

    /// Walk a type's custom constructors (`Money type fn (c: Int) {...}`)
    /// as function bodies are walked, with their parameters bound, so the
    /// calls in them are checked. A record's constructor returns the Map it
    /// is built from, and a constructor of a type over a built-in one a
    /// value of that type: a body that can't be one gets an
    /// `annotation-mismatch` warning.
    fn check_constructor_bodies(&mut self, type_name: &str, constructors: &[FnDef]) {
        let qualified = format!("{}/{}", self.context.current_namespace, type_name);
        let built = match self.named_type_definition(&qualified) {
            Some(td) if td.is_struct => Some(TypeExpr::Map(
                Arc::new(TypeExpr::Any),
                Arc::new(TypeExpr::Any),
            )),
            Some(td) if td.is_enum || td.is_literal_union => None,
            _ => self
                .qualified_types
                .get(&qualified)
                .filter(|base| Self::is_built_in(base))
                .cloned(),
        };
        let saved_constructing = self.constructing_type.replace(qualified.clone());
        for constructor in constructors {
            if let Some(ret_ann) = &constructor.return_type {
                self.warn_unresolved_type_names(ret_ann);
            }
            self.context.push_scope();
            let mut parameter_types = Vec::new();
            for arg in &constructor.args.args {
                let param_type = match &arg.type_annotation {
                    Some(annotation) => {
                        self.parse_type_annotation(annotation, arg.var.src.as_ref())
                    }
                    None => TypeExpr::Any,
                };
                let name = arg.var.sym.name().to_string();
                if arg.lazy {
                    self.context.mark_lazy_param(&name);
                }
                let bound = Self::bound_parameter_type(&constructor.args, arg, param_type.clone());
                self.context.add_parameter(name, bound);
                parameter_types.push(param_type);
            }
            self.in_fn_body += 1;
            let saved_pipe = std::mem::replace(&mut self.in_pipe_flow, false);
            let body_type = self.infer_fn_body(constructor, &parameter_types);
            self.in_pipe_flow = saved_pipe;
            self.in_fn_body -= 1;
            self.context.pop_scope();
            if let Some(built) = &built {
                let src = constructor
                    .args
                    .args
                    .first()
                    .and_then(|a| a.var.src.clone())
                    .or_else(|| self.current_def_src.clone());
                self.warn_annotation_mismatch(
                    type_name,
                    type_name,
                    built,
                    &body_type,
                    None,
                    src.as_ref(),
                );
            }
        }
        self.constructing_type = saved_constructing;
    }

    /// `unresolved-type` warning for each type name in a declaration's
    /// annotation that nothing declares: a record field, a variant payload
    /// or a return type. The same name in a parameter annotation is an
    /// error, but code like this ran on 3.0.0: a constructor tags the
    /// field's value with the unknown name, and a return annotation isn't
    /// checked at run time.
    fn warn_unresolved_type_names(&mut self, annotation: &str) {
        let errors = self.errors.errors.len();
        let _ = self.parse_type_annotation(annotation, None);
        let found: Vec<CompilerError> = self.errors.errors.drain(errors..).collect();
        for error in found {
            let CompilerError::UnresolvedType { type_name, .. } = error else {
                self.errors.errors.push(error);
                continue;
            };
            let message = format!("Unresolved type '{type_name}'");
            let location = self.definition_location_of(&type_name);
            let duplicate = self.errors.warnings.iter().any(|w| {
                matches!(w, CompilerError::Constraint { code: "unresolved-type", location: l, message: m, .. }
                    if *l == location && *m == message)
            });
            if !duplicate {
                self.errors.add_warning(CompilerError::Constraint {
                    code: "unresolved-type",
                    message,
                    help: Some("check the spelling, or declare or import the type".to_string()),
                    warning: true,
                    location,
                });
            }
        }
    }

    /// Parse an annotation whose unresolved names were already reported.
    fn parse_type_annotation_quiet(&mut self, annotation: &str) -> TypeExpr {
        let errors = self.errors.errors.len();
        let parsed = self.parse_type_annotation(annotation, None);
        let mut index = errors;
        while index < self.errors.errors.len() {
            if matches!(
                self.errors.errors[index],
                CompilerError::UnresolvedType { .. }
            ) {
                self.errors.errors.remove(index);
            } else {
                index += 1;
            }
        }
        parsed
    }

    /// Where `name` first appears in the definition being checked, from
    /// the definition's start; the definition itself when it doesn't.
    fn definition_location_of(&self, name: &str) -> Option<ErrorLocation> {
        // The source holds a body's type by the name it is written with.
        let name = local_names::written_name(name);
        let src = self.current_def_src.as_ref()?;
        let file = src.file.as_ref();
        let content = file.and_then(|file| self.errors.source_cache.get(file));
        if let Some(content) = content
            && let Some(offset) = content.get(src.position..).and_then(|rest| rest.find(name))
        {
            let position = src.position + offset;
            let (line, column) = self.calculate_line_column(content, position);
            return Some(ErrorLocation {
                line,
                column,
                position,
                length: name.len(),
                file: file.map(PathBuf::from),
            });
        }
        Some(self.source_to_error_location(src))
    }

    /// Check if a type annotation references an undeclared generic parameter
    fn is_undeclared_generic_type(&self, type_annotation: &str) -> bool {
        // Simple heuristic: single uppercase letter likely indicates a generic type parameter
        // In a more sophisticated system, we'd track declared generic parameters.
        // A one-letter name a type declaration gives (`A type { n: Int }`)
        // is that type.
        type_annotation.len() == 1
            && type_annotation.chars().next().unwrap().is_ascii_uppercase()
            && self.try_resolve_local_type(type_annotation).is_none()
            && self.try_resolve_core_type(type_annotation).is_none()
    }

    /// Parse and resolve a type annotation using proper lexical scoping
    fn parse_type_annotation(&mut self, annotation: &str, source: Option<&Source>) -> TypeExpr {
        let annotation = annotation.trim();

        // Handle optional types (e.g., "Int?" -> Optional(Int))
        if let Some(base_type) = annotation.strip_suffix('?') {
            let inner_type = self.parse_type_annotation(base_type, source);
            return TypeExpr::Optional(Arc::new(inner_type));
        }

        // Handle union types with pipe syntax (e.g., "Int | Dec" -> Union([Int, Dec])).
        // A `|` inside `<...>` or a string literal doesn't split.
        let parts = if annotation.contains('|') {
            crate::lang::ast::split_top_level(annotation, '|')
        } else {
            Vec::new()
        };
        if parts.len() > 1 {
            let type_exprs: Vec<TypeExpr> = parts
                .iter()
                .map(|part| self.parse_type_annotation(part, source))
                .collect();
            return TypeExpr::union_from(type_exprs);
        }

        // Handle literal types (e.g., "\"fast\"", "42", "null")
        if let Some(literal) = crate::lang::ast::LiteralType::parse(annotation) {
            return Self::ast_type_to_type_expr(&crate::lang::ast::TypeExpr::Literal(literal));
        }

        // Handle generic types with angle bracket syntax (e.g., "Vec<Str>" -> Vec(Str))
        if let Some(open_bracket) = annotation.find('<')
            && let Some(close_bracket) = annotation.rfind('>')
        {
            let base_name = annotation[..open_bracket].trim();
            let params_str = &annotation[open_bracket + 1..close_bracket];
            let parts: Vec<&str> = crate::lang::ast::split_top_level(params_str, ',')
                .into_iter()
                .map(str::trim)
                .filter(|part| !part.is_empty())
                .collect();

            // Handle common generic types
            match base_name {
                "Vec" if parts.len() == 1 => {
                    let inner_type = self.parse_type_annotation(parts[0], source);
                    return TypeExpr::Vec(Arc::new(inner_type));
                }
                "Map" if parts.len() == 2 => {
                    let key_type = self.parse_type_annotation(parts[0], source);
                    let value_type = self.parse_type_annotation(parts[1], source);
                    return TypeExpr::Map(Arc::new(key_type), Arc::new(value_type));
                }
                "Vec" | "Map" => {
                    self.report_generic_arity(
                        base_name,
                        if base_name == "Vec" { 1 } else { 2 },
                        parts.len(),
                        source,
                    );
                    for part in &parts {
                        let _ = self.parse_type_annotation(part, source);
                    }
                    return self
                        .try_resolve_builtin_type(base_name)
                        .unwrap_or(TypeExpr::Any);
                }
                // `Fn<A, B, R>`: a function taking `A` and `B` and returning
                // `R`, as the docs write it (`mapper: Fn<Int, Str>`).
                "Fn" if !parts.is_empty() => {
                    let mut types: Vec<TypeExpr> = parts
                        .iter()
                        .map(|part| self.parse_type_annotation(part, source))
                        .collect();
                    let return_type = types.pop().unwrap_or(TypeExpr::Any);
                    return TypeExpr::Function(types.into(), Arc::new(return_type));
                }
                // A flow shape annotation: `All<Vec>`, `All<Map>`.
                "All" => return TypeExpr::Named(annotation.to_string()),
                _ => {
                    // The parameters name types too, as written.
                    let params: Vec<TypeExpr> = parts
                        .iter()
                        .map(|part| self.parse_type_annotation(part, source))
                        .collect();
                    // A built-in type takes no parameters.
                    if let Some(builtin) = self.try_resolve_builtin_type(base_name)
                        && base_name != "Any"
                    {
                        self.report_generic_arity(base_name, 0, parts.len(), source);
                        return builtin;
                    }
                    // Any other base must name a declared type. Only
                    // `Result`'s parameters are tracked (see `ok_type`); any
                    // other stands for the base.
                    return match self.resolve_type_annotation(base_name, source) {
                        TypeExpr::Named(name) if Self::short_type_name(&name) == "Result" => {
                            let result = TypeExpr::Named(name.clone());
                            if Self::names_result(&result) {
                                TypeExpr::Generic(name, params.into())
                            } else {
                                result
                            }
                        }
                        // A type a program declares takes no parameters.
                        TypeExpr::Named(name) if self.declared_outside_hot_std(&name) => {
                            self.report_generic_arity(base_name, 0, parts.len(), source);
                            TypeExpr::Named(name)
                        }
                        TypeExpr::Any => TypeExpr::Any,
                        _ => TypeExpr::Named(annotation.to_string()),
                    };
                }
            }
        }

        // Use proper type resolution instead of hard-coded matching
        self.resolve_type_annotation(annotation, source)
    }

    /// Whether `name` is a record, enum or variant type declared outside
    /// hot-std. Such a type has no type parameters.
    fn declared_outside_hot_std(&self, name: &str) -> bool {
        let fqn = match self.variant_type_parts(name) {
            Some((enum_fqn, _)) => enum_fqn,
            None => match self.declared_type_fqn(name) {
                Some(fqn)
                    if self
                        .context
                        .types
                        .get(&fqn)
                        .is_some_and(|td| td.is_struct || td.is_enum) =>
                {
                    fqn
                }
                _ => return false,
            },
        };
        fqn.rsplit_once('/')
            .is_some_and(|(ns, _)| !crate::lang::runtime::native_core::is_hot_std_namespace(ns))
    }

    /// `InvalidGenericArity` for a generic annotation with the wrong number
    /// of parameters: `Map<Str>`, `Str<Int>`.
    fn report_generic_arity(
        &mut self,
        type_name: &str,
        expected: usize,
        actual: usize,
        source: Option<&Source>,
    ) {
        if expected == actual {
            return;
        }
        let location = source
            .map(|s| self.source_to_error_location(s))
            .or_else(|| self.create_error_location_for_type(type_name));
        let duplicate = self.errors.errors.iter().any(|e| {
            matches!(e, CompilerError::InvalidGenericArity { type_name: t, location: l, .. }
                if t == type_name && *l == location)
        });
        if !duplicate {
            self.errors.errors.push(CompilerError::InvalidGenericArity {
                type_name: type_name.to_string(),
                expected,
                actual,
                location,
            });
        }
    }

    /// Resolve a type annotation using the same lexical scoping as the compiler/VM
    fn resolve_type_annotation(&mut self, type_name: &str, source: Option<&Source>) -> TypeExpr {
        // 1. Check if it's a simple built-in type (no error generation for these)
        if let Some(builtin_type) = self.try_resolve_builtin_type(type_name) {
            return builtin_type;
        }

        // 2. Try lexical scope - local types in current namespace
        if let Some(local_type) = self.try_resolve_local_type(type_name) {
            return local_type;
        }

        // 3. Try core types from hot-std (using same resolution as compiler)
        if let Some(core_type) = self.try_resolve_core_type(type_name) {
            return core_type;
        }

        // 3b. Dotted variant annotations like `Shape.Tri`, and the
        //     synthesized return types of bodyless `Source -> Enum.Variant`
        //     arrows, resolve to the variant's own type `::ns/Shape.Tri`.
        if let Some((enum_name, variant_name)) = type_name.split_once('.')
            && !enum_name.is_empty()
            && !variant_name.is_empty()
            && !variant_name.contains('.')
        {
            // Only accept the dotted form if the enum the name resolves to
            // (local, imported or core, as the VM resolves it) declares the
            // variant, or enrolled it through an arrow. Otherwise fall
            // through so the user gets an UnresolvedType error at the
            // original type_name. A variant is its own type: a value of
            // its enum, and not of a sibling variant.
            if let Some(enum_fqn) = self.enum_fqn(enum_name)
                && let Some(declaration) = self.context.types.get(&enum_fqn)
                && declaration.is_enum
                && declaration.variants.contains(variant_name)
            {
                return TypeExpr::Named(format!("{enum_fqn}.{variant_name}"));
            }
        }

        // 4. Try fully qualified namespaced types
        let missing = self.is_missing_qualified_type(type_name);
        if !missing && let Some(namespaced_type) = self.try_resolve_namespaced_type(type_name) {
            return namespaced_type;
        }

        // 5. Complex type expressions from hot-std (unions, generics, namespaced
        //    forms) are accepted permissively — `parse_type_annotation` already
        //    handles the structural cases above and only the leaf names land
        //    here. Anything that looks structural but slipped through is
        //    treated as `Any` rather than reported.
        if !missing && self.is_complex_type_expression(type_name) {
            tracing::debug!("Allowing complex type expression: {}", type_name);
            return TypeExpr::Any;
        }

        // Unresolved name — emit an UnresolvedType error so type annotations
        // like `: NoSuchType` and `: ::ns/NoSuchType` are caught at compile
        // time, inside function bodies too: a name nothing declares is not
        // an inference gap. A signature is read more than once, so report
        // each name at each place once.
        let location = source
            .map(|s| self.source_to_error_location(s))
            .or_else(|| self.create_error_location_for_type(type_name));
        let duplicate = self.errors.errors.iter().any(|e| {
            matches!(e, CompilerError::UnresolvedType { type_name: t, location: l, .. }
                if t == type_name && *l == location)
        });
        if !duplicate {
            self.errors.errors.push(CompilerError::UnresolvedType {
                type_name: type_name.to_string(),
                namespace: self.context.current_namespace.clone(),
                message: format!("Type '{}' is not defined", type_name),
                location,
            });
        }
        TypeExpr::Any
    }

    /// Try to resolve simple built-in types (Int, Str, etc.)
    fn try_resolve_builtin_type(&self, type_name: &str) -> Option<TypeExpr> {
        // Handle both simple names and Builtin(...) syntax
        let actual_type_name = if type_name.starts_with("Builtin(") && type_name.ends_with(")") {
            // Extract type from Builtin(TypeName) format
            &type_name[8..type_name.len() - 1] // Remove "Builtin(" and ")"
        } else {
            type_name
        };

        match actual_type_name {
            "Int" => Some(TypeExpr::Int),
            "Dec" => Some(TypeExpr::Dec),
            "Str" => Some(TypeExpr::Str),
            "Bool" => Some(TypeExpr::Bool),
            "Bytes" => Some(TypeExpr::Bytes),
            "Byte" => Some(TypeExpr::Byte),
            "Null" => Some(TypeExpr::Null),
            "Any" => Some(TypeExpr::Any),
            // Bare collection names mean "any element/value type" — write `Map<K, V>`
            // explicitly only when the caller wants a constrained generic.
            "Vec" => Some(TypeExpr::Vec(Arc::new(TypeExpr::Any))),
            "Map" => Some(TypeExpr::Map(
                Arc::new(TypeExpr::Any),
                Arc::new(TypeExpr::Any),
            )),
            _ => None,
        }
    }

    /// Try to resolve a bare type name against the types declared in the
    /// current namespace. This mirrors the compiler/VM rule that an unqualified
    /// reference is interpreted relative to the calling namespace before any
    /// global lookup is attempted.
    fn try_resolve_local_type(&self, type_name: &str) -> Option<TypeExpr> {
        // Anything qualified is handled by `try_resolve_namespaced_type`; bare
        // names with separators aren't local references.
        if type_name.contains("::") || type_name.contains('/') {
            return None;
        }
        let qualified = format!("{}/{}", self.context.current_namespace, type_name);
        if let Some(imported) = self.type_imports.get(&qualified) {
            return Some(imported.clone());
        }
        self.qualified_types.get(&qualified).cloned().or_else(|| {
            // Fall back to the in-pass types registered by `process_type_definition`
            // (e.g. types defined later in the same file that haven't been
            // pre-collected yet). `context.types` is keyed by short name
            // across namespaces, so a name that is another namespace's
            // top-level type doesn't count: `Event` in `::app` isn't
            // `::billing/Event`, and is the core `::hot::event/Event` when
            // `::app` declares none, as the VM resolves it.
            if self.context.types.contains_key(type_name)
                && !self.is_foreign_top_level_type(type_name)
            {
                Some(TypeExpr::Named(type_name.to_string()))
            } else {
                None
            }
        })
    }

    /// Whether `short` names a top-level type declared in a namespace other
    /// than the current one. The `::hot::type` primitives (`Fn`, `Map`, ...)
    /// don't count: their bare names unify structurally, which the qualified
    /// names don't. Only reached on the fallback path of
    /// `try_resolve_local_type`, after the current-namespace lookup missed.
    fn is_foreign_top_level_type(&self, short: &str) -> bool {
        // Indexed by short name once per registry generation: a scan of
        // every qualified type per lookup made bare-name resolution (`Fn`,
        // a core type) cost the size of the program.
        let mut cache = self.short_type_namespaces.borrow_mut();
        if cache
            .as_ref()
            .is_none_or(|(generation, _)| *generation != self.registry_generation)
        {
            let mut index = ShortTypeNamespaces::new();
            for qualified in self.qualified_types.keys() {
                if let Some((ns, name)) = qualified.rsplit_once('/')
                    && ns != "::hot::type"
                {
                    index
                        .entry(name.to_string())
                        .or_default()
                        .push(ns.to_string());
                }
            }
            *cache = Some((self.registry_generation, index));
        }
        cache
            .as_ref()
            .and_then(|(_, index)| index.get(short))
            .is_some_and(|namespaces| {
                namespaces
                    .iter()
                    .any(|ns| *ns != self.context.current_namespace)
            })
    }

    /// Try to resolve a bare type name as a core (auto-imported) type from any
    /// namespace, the same way the compiler treats `core: true` variables.
    fn try_resolve_core_type(&self, type_name: &str) -> Option<TypeExpr> {
        if type_name.contains("::") || type_name.contains('/') {
            return None;
        }
        let qualified = self.core_types.get(type_name)?;
        self.qualified_types.get(qualified).cloned()
    }

    /// Try to resolve a fully qualified type name. Honors namespace aliases
    /// declared at the top of the current namespace (e.g. `::ctx ::hot::ctx`),
    /// then looks the canonical name up in the qualified-type registry built
    /// from the program's `TypeDef` declarations.
    fn try_resolve_namespaced_type(&self, type_name: &str) -> Option<TypeExpr> {
        if !type_name.starts_with("::") {
            return None;
        }

        // Split into namespace and short name so we can rewrite the namespace
        // through any active alias before lookup.
        let canonical = if let Some(slash_idx) = type_name.rfind('/') {
            let (ns_part, short_part) = type_name.split_at(slash_idx);
            let resolved_ns = self
                .context
                .resolve_alias(ns_part)
                .map(|s| s.as_str())
                .unwrap_or(ns_part);
            format!("{}{}", resolved_ns, short_part)
        } else {
            type_name.to_string()
        };

        if let Some(t) = self.qualified_types.get(&canonical) {
            return Some(t.clone());
        }
        // A var import of a type (`Point ::a/Point` in `::b`) names the
        // imported type by its qualified path too: `::b/Point`.
        if let Some(imported) = self.type_imports.get(&canonical) {
            return Some(imported.clone());
        }

        // Belt-and-suspenders: when the program is compiled without `hot-std`
        // (e.g. an isolated unit test of the type checker), the registry won't
        // contain `::hot::type/<Primitive>`. Fall back to the hard-coded
        // primitive list so those references still unify with the bare names.
        if let Some(short) = canonical.strip_prefix("::hot::type/")
            && let Some(builtin) = self.try_resolve_builtin_type(short)
        {
            return Some(builtin);
        }

        // Unknown qualified types stay permissive here: the namespace may be one
        // this program doesn't hold. `is_missing_qualified_type` finds the rest.
        Some(TypeExpr::Named(canonical))
    }

    /// Whether `type_name` is a qualified name in a namespace the program
    /// holds, which declares nothing of that name. `::ns/Enum.Variant` counts
    /// by its `Enum`. Any top-level name counts, as an import of a type is a
    /// plain var, and so does a type declared in a function body.
    fn is_missing_qualified_type(&self, type_name: &str) -> bool {
        let Some((prefix, short)) = type_name.rsplit_once('/') else {
            return false;
        };
        let is_leaf = short
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '.'));
        if !prefix.starts_with("::") || !is_leaf {
            return false;
        }
        let namespace = self
            .context
            .resolve_alias(prefix)
            .map_or(prefix, String::as_str);
        let member = short.split('.').next().unwrap_or(short);
        let name = format!("{namespace}/{member}");
        self.held_namespaces.contains(namespace)
            && !self.declared_names.contains(&name)
            && !self.qualified_types.contains_key(&name)
    }

    /// Check if a type name represents a complex type expression that should be allowed
    fn is_complex_type_expression(&self, type_name: &str) -> bool {
        // Detect complex type expressions from hot-std that use special syntax
        // Be more specific to avoid false positives
        // Debug-format patterns:
        type_name.contains("Union(")
            || type_name.contains("Generic(")
            || type_name.contains("Builtin(")
            || type_name.contains("[")
            // New display format patterns:
            || type_name.contains(" | ")  // Union types: "Int | Dec"
            || type_name.contains('<')    // Generic types: "Vec<Str>"
            || type_name.starts_with("::") // Namespaced types
        // Note: We intentionally do NOT include Named() expressions here
        // because simple Named("SomeType") should be validated as regular types
    }

    /// The parameter at `position` of `sig`, a rest parameter standing for
    /// every position from its own on.
    fn parameter_at(sig: &FunctionSignature, position: usize) -> Option<&TypeExpr> {
        sig.parameter_types
            .get(position)
            .or_else(|| sig.parameter_types.last().filter(|_| sig.variadic))
    }

    /// How many arguments of a call have a known position: those before its
    /// first spread, whose length is only known at runtime.
    fn positioned_args(fn_call: &FnCall) -> usize {
        fn_call
            .args
            .iter()
            .position(|arg| arg.spread)
            .unwrap_or(fn_call.args.len())
    }

    /// Whether `sig` can take a call. A spread may stand for any number of
    /// arguments, so `written` is then only the least the call passes.
    fn arity_fits(sig: &FunctionSignature, written: usize, has_spread: bool) -> bool {
        let params = sig.parameter_types.len();
        match (sig.variadic, has_spread) {
            (true, true) => true,
            // A rest parameter can be empty.
            (true, false) => written + 1 >= params,
            (false, true) => written <= params,
            (false, false) => written == params,
        }
    }

    /// The parameter count of the overloads the VM dispatches a call of
    /// `written` arguments among, when the call has no open spread: those
    /// declaring exactly that many (fixed or variadic), as the call's
    /// `name/N` key finds them; else the variadic ones with the most
    /// parameters below it; else those whose rest is left empty. A
    /// variadic overload with fewer parameters never takes a call a
    /// fixed-arity one of its count takes.
    fn dispatched_arity(
        signatures: &[FunctionSignature],
        written: usize,
        has_spread: bool,
    ) -> Option<usize> {
        if has_spread {
            return None;
        }
        let count = |sig: &FunctionSignature| sig.parameter_types.len();
        if signatures.iter().any(|sig| count(sig) == written) {
            return Some(written);
        }
        signatures
            .iter()
            .filter(|sig| sig.variadic && count(sig) < written)
            .map(count)
            .max()
            .or_else(|| {
                signatures
                    .iter()
                    .any(|sig| sig.variadic && count(sig) == written + 1)
                    .then_some(written + 1)
            })
    }

    /// The arguments a call writes out, the piped value, and the items of
    /// a spread Vec literal (`...[1, 2]`), whose count is known.
    fn written_args(&self, fn_call: &FnCall) -> usize {
        let written: usize = fn_call
            .args
            .iter()
            .map(|arg| match arg.spread {
                false => 1,
                true => Self::spread_literal_len(&arg.value).unwrap_or(0),
            })
            .sum();
        written + usize::from(self.in_pipe_flow)
    }

    /// The number of values a spread argument stands for, when it spreads
    /// a Vec literal of plain values.
    fn spread_literal_len(value: &Value) -> Option<usize> {
        match value {
            Value::Val(Val::Vec(items), _)
                if !items.iter().any(|item| matches!(item, Val::Box(_))) =>
            {
                Some(items.len())
            }
            _ => None,
        }
    }

    /// Whether a call spreads a value whose length isn't known.
    fn has_open_spread(fn_call: &FnCall) -> bool {
        fn_call
            .args
            .iter()
            .any(|arg| arg.spread && Self::spread_literal_len(&arg.value).is_none())
    }

    /// Whether an argument's type says which overload the VM runs: one
    /// kind of value, and not `Any`, a union, an optional, a `Result` or a
    /// name this can't resolve.
    fn is_precise_arg(&self, t: &TypeExpr) -> bool {
        match t {
            TypeExpr::Any
            | TypeExpr::Never
            | TypeExpr::Union(_)
            | TypeExpr::Optional(_)
            | TypeExpr::Lazy(_)
            | TypeExpr::Variadic(_)
            | TypeExpr::Generic(_, _)
            | TypeExpr::Namespace(_)
            | TypeExpr::TypeRef(_) => false,
            TypeExpr::Newtype(_, inner) => self.is_precise_arg(inner),
            TypeExpr::Named(name) => {
                !Self::names_result(t)
                    && (self.variant_type_parts(name).is_some()
                        || self.named_type_definition(name).is_some())
            }
            _ => true,
        }
    }

    /// The piped value's type when a check can trust it (see
    /// [`Self::is_precise_arg`]), else `None`. Only in a pipe stage.
    fn trusted_piped<'a>(&self, piped: Option<&'a TypeExpr>) -> Option<&'a TypeExpr> {
        piped.filter(|t| self.in_pipe_flow && self.is_precise_arg(t))
    }

    /// How `param` takes an argument of type `actual` (written as `value`,
    /// when known), as the VM's `overload_param_rank` ranks it, or `None`
    /// when it doesn't take it.
    fn param_rank(
        &self,
        param: &TypeExpr,
        actual: &TypeExpr,
        value: Option<&Value>,
    ) -> Option<u32> {
        if matches!(param, TypeExpr::Any) || matches!(actual, TypeExpr::Any) {
            return Some(RANK_ANY);
        }
        // A literal argument also fits a literal-union parameter that takes
        // its value, and only such a one when the union is closed: the VM
        // tests the value against its members.
        let literal = value.and_then(Self::literal_type_of_value);
        let compatible = match &literal {
            Some(lit) => self.literal_param_takes(param, actual, lit),
            None => self.types_are_compatible(param, actual),
        };
        if !compatible {
            // A whole Dec is taken as an Int, which only a literal shows
            // here; any other Dec may be whole.
            if self.dec_converts(param, actual, value) {
                return Some(RANK_CONVERT);
            }
            // Last resort: a directly registered `actual -> param` arrow.
            return self.coercion_available(actual, param).then_some(RANK_ARROW);
        }
        Some(self.compatible_rank(param, literal.as_ref().unwrap_or(actual)))
    }

    /// Whether a number literal is an Int, or a Dec that converts to one.
    /// A collection literal is one when each number in it is.
    fn may_be_whole(literal: &Val) -> bool {
        match literal {
            Val::Dec(d) => d.floor() == *d && d.to_i64().is_ok(),
            Val::Vec(items) => items.iter().all(Self::may_be_whole),
            Val::Map(map) => map.values().all(Self::may_be_whole),
            Val::Box(boxed) => match boxed.as_any().downcast_ref::<crate::lang::ast::AstNode>() {
                Some(crate::lang::ast::AstNode(Value::Val(held, _))) => Self::may_be_whole(held),
                _ => true,
            },
            _ => true,
        }
    }

    /// Whether a constructor or field declared `expected` converts a number
    /// of type `actual`, written as `literal` when it is one: an Int at a
    /// Dec, or a whole Dec at an Int.
    fn number_converts(expected: &TypeExpr, actual: &TypeExpr, literal: Option<&Val>) -> bool {
        let is_dec = |t: &TypeExpr| matches!(t, TypeExpr::Dec);
        let is_number = |t: &TypeExpr| matches!(t, TypeExpr::Int | TypeExpr::Dec);
        is_number(actual)
            && (Self::accepts(expected, &is_dec)
                || (literal.is_none_or(Self::may_be_whole) && Self::accepts(expected, &is_number)))
    }

    /// Whether `param` takes a Dec argument (written as `value`, when
    /// known) as the whole number it is, or may be.
    fn dec_converts(&self, param: &TypeExpr, actual: &TypeExpr, value: Option<&Value>) -> bool {
        if let Some(Value::Val(literal, _)) = value
            && !Self::may_be_whole(literal)
        {
            return false;
        }
        self.compare_steps.set(0);
        self.fits_converted(param, actual)
    }

    /// Whether `param` takes a literal argument `literal` (of type
    /// `actual`): some member of it takes the literal's value, or the
    /// argument's type when that member isn't a closed literal union, as
    /// the VM tests the value against a closed one's members (`"c"` fits
    /// no `Status | Int` for a `Status type "a" | "b"`).
    fn literal_param_takes(&self, param: &TypeExpr, actual: &TypeExpr, literal: &TypeExpr) -> bool {
        if self.types_are_compatible(param, literal) {
            return true;
        }
        // (`literal_union_subject` is asked last: it may scan the types.)
        let literal_union = || self.literal_union_subject(param);
        match param.base() {
            // A union of literals is open or closed as a whole; a mixed one
            // takes the literal when one of its members does.
            TypeExpr::Union(members) if literal_union().is_none() => members
                .iter()
                .any(|member| self.literal_param_takes(member, actual, literal)),
            TypeExpr::Optional(inner) if matches!(inner.as_ref(), TypeExpr::Union(_)) => {
                self.literal_param_takes(inner, actual, literal)
            }
            _ => {
                self.types_are_compatible(param, actual)
                    && !literal_union().is_some_and(|union| !union.is_open)
            }
        }
    }

    /// The rank of a parameter that takes an argument of type `actual`.
    /// Only a single declared type that is the argument's own is exact; a
    /// union member or a nullable type is loose, and a name nothing
    /// declares ranks below `Any`, as it may be anything.
    fn compatible_rank(&self, param: &TypeExpr, actual: &TypeExpr) -> u32 {
        match param {
            TypeExpr::Any => RANK_ANY,
            TypeExpr::Newtype(_, inner) => self.compatible_rank(inner, actual),
            TypeExpr::Optional(inner) => {
                if matches!(**inner, TypeExpr::Any) {
                    RANK_ANY
                } else if matches!(
                    actual,
                    TypeExpr::Null | TypeExpr::Literal(LiteralType::Null)
                ) {
                    RANK_LOOSE
                } else {
                    self.compatible_rank(inner, actual).max(RANK_LOOSE)
                }
            }
            TypeExpr::Union(members) => members
                .iter()
                .filter(|member| self.types_are_compatible(member, actual))
                .map(|member| self.compatible_rank(member, actual).max(RANK_LOOSE))
                .min()
                .unwrap_or(RANK_LOOSE),
            // A Result parameter receives any argument as it is.
            TypeExpr::Named(name)
                if name.strip_prefix("::hot::type/").unwrap_or(name) == "Result" =>
            {
                RANK_ANY
            }
            TypeExpr::Named(name)
                if Self::short_type_name(name) != "Fn"
                    && !Self::names_result(param)
                    && self.variant_type_parts(name).is_none()
                    && self.named_type_definition(name).is_none() =>
            {
                RANK_UNKNOWN
            }
            _ if self.exact_param(param, actual) => RANK_EXACT,
            // Exact numbers convert: an Int at `Dec`, a whole Dec at `Int`.
            TypeExpr::Dec
                if matches!(
                    actual,
                    TypeExpr::Int | TypeExpr::Literal(LiteralType::Int(_))
                ) =>
            {
                RANK_CONVERT
            }
            TypeExpr::Int
                if matches!(
                    actual,
                    TypeExpr::Dec | TypeExpr::Literal(LiteralType::Dec(_))
                ) =>
            {
                RANK_CONVERT
            }
            _ => RANK_LOOSE,
        }
    }

    /// Whether `param` declares the argument's own type.
    fn exact_param(&self, param: &TypeExpr, actual: &TypeExpr) -> bool {
        match (param.base(), actual.base()) {
            (TypeExpr::Int, TypeExpr::Int | TypeExpr::Literal(LiteralType::Int(_)))
            | (TypeExpr::Dec, TypeExpr::Dec | TypeExpr::Literal(LiteralType::Dec(_)))
            | (TypeExpr::Str, TypeExpr::Str | TypeExpr::Literal(LiteralType::Str(_)))
            | (TypeExpr::Bool, TypeExpr::Bool | TypeExpr::Literal(LiteralType::Bool(_)))
            | (TypeExpr::Null, TypeExpr::Null | TypeExpr::Literal(LiteralType::Null))
            | (TypeExpr::Bytes, TypeExpr::Bytes)
            | (TypeExpr::Byte, TypeExpr::Byte)
            | (TypeExpr::Vec(_), TypeExpr::Vec(_))
            | (TypeExpr::Map(_, _), TypeExpr::Map(_, _))
            // A plain record is a Map, as the VM dispatches it.
            | (TypeExpr::Map(_, _), TypeExpr::Record { nominal: false, .. })
            | (TypeExpr::Function(_, _), TypeExpr::Function(_, _)) => true,
            (TypeExpr::Literal(a), TypeExpr::Literal(b)) => a == b,
            (TypeExpr::Named(name), TypeExpr::Function(_, _)) => {
                Self::short_type_name(name) == "Fn"
            }
            (TypeExpr::Named(declared), TypeExpr::Named(given))
            | (
                TypeExpr::Named(declared),
                TypeExpr::Record {
                    type_name: Some(given),
                    nominal: true,
                    ..
                },
            ) => self.type_names_match(declared, given),
            _ => false,
        }
    }

    /// Whether `actual` is a variant whose record payload `param` takes. A
    /// function's parameter check reads such a variant through to its
    /// payload (`takes-draft(Order.Draft(d))`); overload dispatch goes by the
    /// variant's tag, so only a function of one signature takes it this way.
    /// A record's field takes it too, and builds the payload's record.
    fn variant_reads_through_to(&mut self, param: &TypeExpr, actual: &TypeExpr) -> bool {
        let Some((enum_fqn, variant)) =
            Self::type_expr_name(actual).and_then(|name| self.variant_type_parts(name))
        else {
            return false;
        };
        self.variant_payload_type(&enum_fqn, &variant)
            .is_some_and(|payload| {
                self.payload_reads_through(&payload)
                    && self.param_rank(param, &payload, None).is_some()
            })
    }

    /// Whether `param` declares the enum of the variant `actual` is
    /// (`Action` for an `Action.AddItem`). It takes the variant exactly, but
    /// doesn't declare its own type, which the VM's tie-break prefers.
    fn variant_at_its_enum(&self, param: &TypeExpr, actual: &TypeExpr) -> bool {
        let (TypeExpr::Named(declared), Some(given)) = (param, Self::type_expr_name(actual)) else {
            return false;
        };
        declared != given
            && self.variant_type_parts(given).is_some()
            && self.variant_type_parts(declared).is_none()
    }

    /// How `sig` takes a call, or `None` when its arity or an argument with
    /// a known position doesn't fit. `arg_types` are the call's written
    /// arguments; `piped`, the type of the value a pipe passes first, when
    /// it can be trusted (see [`Self::trusted_piped`]).
    fn signature_fit(
        &self,
        sig: &FunctionSignature,
        fn_call: &FnCall,
        arg_types: &[TypeExpr],
        piped: Option<&TypeExpr>,
        piped_head: Option<&Value>,
    ) -> Option<SignatureFit> {
        let positioned = Self::positioned_args(fn_call);
        let has_spread = Self::has_open_spread(fn_call);
        if !Self::arity_fits(sig, self.written_args(fn_call), has_spread) {
            return None;
        }
        let mut fit = SignatureFit {
            rank: 0,
            own_types: true,
        };
        let mut take = |param: &TypeExpr, actual: &TypeExpr, value: Option<&Value>| {
            let rank = self.param_rank(param, actual, value)?;
            fit.rank = fit.rank.saturating_add(rank);
            fit.own_types &= rank == RANK_EXACT && !self.variant_at_its_enum(param, actual);
            Some(())
        };
        // Note the canonical argument order is
        // `types_are_compatible(expected, actual)`.
        let param_offset = usize::from(self.in_pipe_flow);
        if let Some(piped) = piped
            && let Some(param) = Self::parameter_at(sig, 0)
        {
            take(param, piped, piped_head)?;
        }
        for (i, (arg, actual)) in fn_call
            .args
            .iter()
            .zip(arg_types)
            .take(positioned)
            .enumerate()
        {
            if let Some(param) = Self::parameter_at(sig, i + param_offset) {
                take(param, actual, Some(&arg.value))?;
            }
        }
        Some(fit)
    }

    /// The overloads that take a call, and the one the VM runs when the
    /// arguments' types tell (`chosen`): the most specific by summed rank,
    /// then one declaring every argument's own type, then the last
    /// declared, as the VM breaks ties. `ambiguous` when overloads that
    /// declare different types tie.
    fn choose_signature<'a>(
        &self,
        fn_call: &FnCall,
        arg_types: &[TypeExpr],
        piped: Option<&TypeExpr>,
        piped_head: Option<&Value>,
        signatures: &'a [FunctionSignature],
        project_function: bool,
    ) -> SignatureChoice<'a> {
        let written = self.written_args(fn_call);
        let has_spread = Self::has_open_spread(fn_call);
        // A project function's call reaches only the overloads of one
        // parameter count (see `dispatched_arity`).
        let group = project_function
            .then(|| Self::dispatched_arity(signatures, written, has_spread))
            .flatten();
        let fits: Vec<(&'a FunctionSignature, SignatureFit)> = signatures
            .iter()
            .filter(|sig| group.is_none_or(|count| sig.parameter_types.len() == count))
            .filter_map(|sig| {
                let fit = self.signature_fit(sig, fn_call, arg_types, piped, piped_head)?;
                Some((sig, fit))
            })
            .collect();
        let positioned = Self::positioned_args(fn_call);
        let precise = positioned == fn_call.args.len()
            && arg_types.iter().all(|t| self.is_precise_arg(t))
            && (!self.in_pipe_flow || piped.is_some());
        let mut choice = SignatureChoice {
            accepting: fits.iter().map(|(sig, _)| *sig).collect(),
            chosen: None,
            ambiguous: false,
            by_tag: None,
        };
        // A plain Map may stand for a record, in an argument typed as
        // either, so of overloads on a record and on a Map either may run.
        let reached: Vec<&'a FunctionSignature> = signatures
            .iter()
            .filter(|sig| match group {
                Some(count) => sig.parameter_types.len() == count,
                None => Self::arity_fits(sig, written, has_spread),
            })
            .collect();
        if project_function
            && reached.len() > 1
            && self.map_may_be_a_record(fn_call, arg_types, piped, &reached)
        {
            choice.by_tag = Some(reached);
            return choice;
        }
        if self.aliases_decide(&choice.accepting, fn_call, arg_types, piped, piped_head) {
            return choice;
        }
        if !precise {
            return choice;
        }
        let Some(best) = fits.iter().map(|(_, fit)| fit.rank).min() else {
            return choice;
        };
        let mut tied: Vec<&(&FunctionSignature, SignatureFit)> =
            fits.iter().filter(|(_, fit)| fit.rank == best).collect();
        if tied.iter().any(|(_, fit)| fit.own_types) {
            tied.retain(|(_, fit)| fit.own_types);
        }
        // The VM runs the last declared of tied overloads. hot-std's
        // native built-ins list a narrow form before a broad one
        // (`(...Int) -> Int`, `(...Int | Dec) -> Int | Dec`), and the
        // narrowest that takes the arguments is the result they give.
        let chosen = if project_function {
            tied.last()
        } else {
            tied.first()
        }
        .map(|(sig, _)| *sig);
        choice.ambiguous = tied.iter().any(|(sig, _)| {
            chosen.is_some_and(|chosen| {
                sig.parameter_types != chosen.parameter_types || sig.variadic != chosen.variadic
            })
        });
        choice.chosen = chosen;
        choice
    }

    /// Each argument of a call whose position is known: the position, its
    /// type, and the value as written.
    fn positions<'t>(
        &self,
        fn_call: &'t FnCall,
        arg_types: &'t [TypeExpr],
        piped: Option<&'t TypeExpr>,
        piped_head: Option<&'t Value>,
    ) -> impl Iterator<Item = (usize, &'t TypeExpr, Option<&'t Value>)> {
        let offset = usize::from(self.in_pipe_flow);
        let written = fn_call.args.iter().zip(arg_types);
        piped.map(|ty| (0, ty, piped_head)).into_iter().chain(
            written
                .take(Self::positioned_args(fn_call))
                .enumerate()
                .map(move |(i, (arg, ty))| (i + offset, ty, Some(&arg.value))),
        )
    }

    /// Whether the overloads that take a call differ in an alias that
    /// decides which one runs. Overloads of `Usd` and `Eur`, or of a
    /// refinement and what it refines, read the same here, while the VM goes
    /// by the value's tag or tests it. The members of a literal union do
    /// tell, for an argument that is none of them: `1` is as good for
    /// `Status | Int` as for `Other | Int`.
    fn aliases_decide(
        &self,
        accepting: &[&FunctionSignature],
        fn_call: &FnCall,
        arg_types: &[TypeExpr],
        piped: Option<&TypeExpr>,
        piped_head: Option<&Value>,
    ) -> bool {
        let Some((first, rest)) = accepting.split_first() else {
            return false;
        };
        if rest.iter().all(|sig| sig.aliased == first.aliased) {
            return false;
        }
        let count = accepting.iter().map(|sig| sig.aliased.len()).max();
        (0..count.unwrap_or(0)).any(|position| {
            let alias = |sig: &FunctionSignature| sig.aliased.get(position).cloned().flatten();
            if rest.iter().all(|sig| alias(sig) == alias(first)) {
                return false;
            }
            if accepting
                .iter()
                .any(|sig| alias(sig).is_some_and(|alias| !alias.literals_only))
            {
                return true;
            }
            let Some((_, ty, value)) = self
                .positions(fn_call, arg_types, piped, piped_head)
                .find(|(at, ..)| *at == position)
            else {
                return true;
            };
            let written = value.and_then(Self::literal_type_of_value);
            let may_be_member = |member: &TypeExpr| match (&written, member) {
                (Some(written), TypeExpr::Literal(_)) => written == member,
                (None, TypeExpr::Literal(_)) => {
                    self.types_are_compatible(member, ty) || self.types_are_compatible(ty, member)
                }
                _ => false,
            };
            accepting
                .iter()
                .filter_map(|sig| Self::parameter_at(sig, position))
                .any(|param| Self::accepts(param, &may_be_member))
        })
    }

    /// Whether an argument is a Map without a known tag, or is declared a
    /// record that a plain Map may stand for, where one of `signatures`
    /// takes a record and another a Map.
    fn map_may_be_a_record(
        &self,
        fn_call: &FnCall,
        arg_types: &[TypeExpr],
        piped: Option<&TypeExpr>,
        signatures: &[&FunctionSignature],
    ) -> bool {
        let is_record = |t: &TypeExpr| self.is_record_type(t);
        let is_map = |t: &TypeExpr| matches!(t, TypeExpr::Map(_, _));
        for (position, ty, _) in self.positions(fn_call, arg_types, piped, None) {
            let plain = matches!(
                ty.base(),
                TypeExpr::Map(_, _) | TypeExpr::Record { nominal: false, .. }
            );
            if !plain && !(matches!(ty, TypeExpr::Named(_)) && is_record(ty)) {
                continue;
            }
            let takes = |test: &dyn Fn(&TypeExpr) -> bool| {
                signatures.iter().any(|sig| {
                    Self::parameter_at(sig, position).is_some_and(|p| Self::accepts(p, test))
                })
            };
            // `Any` takes a Map only when no record parameter does.
            let takes_map = takes(&is_map) || (plain && takes(&|t| *t == TypeExpr::Any));
            if takes_map && takes(&is_record) {
                return true;
            }
        }
        false
    }

    /// What a call returns: the chosen overload's declared return type, or,
    /// when the arguments don't tell which one runs, any accepting one's.
    /// When that is left to an argument of unknown type (`Any`) and the
    /// overloads return different types, the result is unknown too: `add(d,
    /// 1)` with an untyped `d` may be an Int or a Dec, and checking the
    /// result as `Int | Dec` would reject both.
    fn chosen_return_type(choice: &SignatureChoice<'_>, unknown_args: bool) -> Option<TypeExpr> {
        match choice.chosen {
            Some(sig) => Some(sig.return_type.clone()),
            None if choice.accepting.is_empty() => None,
            None => {
                let returned =
                    Self::union_of(choice.accepting.iter().map(|sig| sig.return_type.clone()));
                let differ = choice
                    .accepting
                    .iter()
                    .any(|sig| sig.return_type != choice.accepting[0].return_type);
                Some(if unknown_args && differ {
                    TypeExpr::Any
                } else {
                    returned
                })
            }
        }
    }

    /// The declared type a project function's call returns, when it is a
    /// declared type whose values carry its tag (see
    /// [`Self::is_nominal_type`]): the chosen overload's, or the one every
    /// overload that takes the call declares. A tie between overloads that
    /// declare different types tells none.
    fn chosen_nominal_return(choice: &SignatureChoice<'_>) -> Option<TypeExpr> {
        if let Some(sig) = choice.chosen
            && !choice.ambiguous
        {
            return sig.nominal_return.clone();
        }
        let (first, rest) = choice
            .by_tag
            .as_ref()
            .unwrap_or(&choice.accepting)
            .split_first()?;
        let declared = first.nominal_return.as_ref()?;
        rest.iter()
            .all(|sig| sig.nominal_return.as_ref() == Some(declared))
            .then(|| declared.clone())
    }

    /// `ambiguous-overload` warning: overloads of a project function that
    /// declare different types take a call equally well. The VM then runs
    /// the last declared one, so the choice rests on declaration order.
    fn warn_ambiguous_overload(&mut self, fn_call: &FnCall, func_name: &str) {
        let location = fn_call
            .src
            .as_ref()
            .map(|s| self.source_to_error_location(s));
        if self.warned_at("ambiguous-overload", &location) {
            return;
        }
        self.errors.add_warning(CompilerError::Constraint {
            code: "ambiguous-overload",
            message: format!(
                "more than one overload of `{func_name}` takes these arguments equally well, so \
                 the last one declared runs"
            ),
            help: Some(
                "declare the arguments' own types in the overload that should run".to_string(),
            ),
            warning: true,
            location,
        });
    }

    /// Validate function call arguments against parameter types (for multiple arities).
    /// `arg_types` are the call's written arguments, inferred once by the
    /// caller.
    #[allow(clippy::too_many_arguments)]
    fn validate_function_call_arguments(
        &mut self,
        fn_call: &FnCall,
        arg_types: &[TypeExpr],
        piped: Option<&TypeExpr>,
        piped_head: Option<&Value>,
        func_name: &str,
        project_function: bool,
        signatures: &[FunctionSignature],
    ) {
        // The pipe context only applies to THIS call, whose first arg is the
        // piped value.
        let in_pipe_flow = self.in_pipe_flow;
        let call_arity = self.written_args(fn_call);
        let positioned = Self::positioned_args(fn_call);
        let has_spread = Self::has_open_spread(fn_call);

        // Check if any signature matches the arity
        let matching_arity_sigs: Vec<&FunctionSignature> = signatures
            .iter()
            .filter(|sig| Self::arity_fits(sig, call_arity, has_spread))
            .collect();

        // A project function's call reaches only the overloads of one
        // parameter count (see `dispatched_arity`).
        let matching_arity_sigs = match project_function
            .then(|| Self::dispatched_arity(signatures, call_arity, has_spread))
            .flatten()
        {
            Some(count) => matching_arity_sigs
                .into_iter()
                .filter(|sig| sig.parameter_types.len() == count)
                .collect(),
            None => matching_arity_sigs,
        };

        if matching_arity_sigs.is_empty() {
            // No signature with matching arity found
            let mut available_arities: Vec<String> = signatures
                .iter()
                .map(|sig| {
                    if sig.variadic {
                        // Show minimum arity (params - 1) for variadic
                        let min = if !sig.parameter_types.is_empty() {
                            sig.parameter_types.len() - 1
                        } else {
                            0
                        };
                        format!("{}+", min)
                    } else {
                        sig.parameter_types.len().to_string()
                    }
                })
                .collect();
            // A core function in two namespaces has two signatures of one arity.
            let mut seen = std::collections::HashSet::new();
            available_arities.retain(|arity| seen.insert(arity.clone()));

            let message = if available_arities.len() == 1 {
                let sig = &signatures[0];
                let expected = if sig.variadic && !sig.parameter_types.is_empty() {
                    sig.parameter_types.len() - 1
                } else {
                    sig.parameter_types.len()
                };
                if sig.variadic {
                    format!(
                        "Function '{}' expects at least {} arguments, but {} were provided",
                        func_name, expected, call_arity
                    )
                } else {
                    format!(
                        "Function '{}' expects {} arguments, but {} were provided",
                        func_name, expected, call_arity
                    )
                }
            } else {
                format!(
                    "Function '{}' expects {} arguments, but {} were provided. Available arities: {}",
                    func_name,
                    available_arities.join(" or "),
                    call_arity,
                    available_arities.join(", ")
                )
            };

            // The arity nearest the call's is the one it most likely meant.
            let expected = signatures
                .iter()
                .map(|sig| sig.parameter_types.len())
                .min_by_key(|arity| arity.abs_diff(call_arity))
                .unwrap_or(0);
            self.errors.errors.push(CompilerError::ArityMismatch {
                func_name: func_name.to_string(),
                expected,
                actual: call_arity,
                message,
                location: fn_call
                    .src
                    .as_ref()
                    .map(|s| self.source_to_error_location(s))
                    .or_else(|| self.create_error_location_for_function_call(func_name)),
            });
            return;
        }

        // Check type compatibility for matching arity signatures. In a pipe
        // stage the piped value is the first argument, checked when its
        // type can be trusted (`piped`).
        //
        // Strategy: walk every matching-arity signature and remember the
        // per-signature type errors. If any signature accepts the call we
        // bail out cleanly. Otherwise one overload is reported by its
        // mismatched arguments, and several as one error naming the call's
        // argument types, as an error against an arbitrary overload misleads.
        let param_offset = if in_pipe_flow { 1 } else { 0 };
        // Each mismatch: the argument (`None` for the piped value), and the
        // declared and actual types.
        // and whether it is definite (see `is_definite_argument`).
        type Mismatch = (Option<usize>, TypeExpr, TypeExpr, bool);
        let mut best_errors: Option<Vec<Mismatch>> = None;
        // Whether every rejecting overload rejects a definite argument (see
        // `is_definite_argument`). Only then can a body report the call
        // without trusting inference.
        let mut definite_rules_out_all = true;
        let definite_args: Vec<bool> = fn_call
            .args
            .iter()
            .zip(arg_types)
            .map(|(arg, actual)| self.is_definite_argument(Some(&arg.value), actual))
            .collect();
        let definite_piped = piped_head.is_some_and(Self::is_literal_argument)
            || piped.is_some_and(|t| self.is_definite_argument(None, t));
        let is_definite = |i: Option<usize>| match i {
            Some(i) => definite_args.get(i).copied().unwrap_or(false),
            None => definite_piped,
        };
        let mut distinct: Vec<&FunctionSignature> = Vec::new();
        for sig in &matching_arity_sigs {
            if !distinct.iter().any(|known| {
                known.parameter_types == sig.parameter_types && known.variadic == sig.variadic
            }) {
                distinct.push(sig);
            }
        }
        for sig in &matching_arity_sigs {
            let mut type_errors: Vec<Mismatch> = Vec::new();
            let mut passed: Vec<(Option<usize>, Option<&Value>, &TypeExpr, usize)> = Vec::new();
            if let Some(piped) = piped {
                passed.push((None, piped_head, piped, 0));
            }
            for (i, (arg, actual_type)) in fn_call
                .args
                .iter()
                .zip(arg_types)
                .take(positioned)
                .enumerate()
            {
                passed.push((Some(i), Some(&arg.value), actual_type, i + param_offset));
            }
            for (i, value, actual_type, position) in passed {
                if let Some(expected_type) = Self::parameter_at(sig, position)
                    && self.param_rank(expected_type, actual_type, value).is_none()
                    && !(distinct.len() == 1
                        && self.variant_reads_through_to(expected_type, actual_type))
                {
                    // A value of an enum may be the variant a parameter takes.
                    let definite =
                        is_definite(i) && !self.enum_may_be_variant(actual_type, expected_type);
                    type_errors.push((i, expected_type.clone(), actual_type.clone(), definite));
                }
            }

            if type_errors.is_empty() {
                // Found a matching signature with compatible types
                return;
            }

            if !type_errors.iter().any(|(_, _, _, definite)| *definite) {
                definite_rules_out_all = false;
            }

            // Track the closest-matching signature so we can report against
            // it if no overload ends up accepting the call.
            match &best_errors {
                Some(existing) if existing.len() <= type_errors.len() => {}
                _ => best_errors = Some(type_errors),
            }
        }

        // No overload accepted the call. Inside a fn / lambda body (see
        // `in_fn_body` docs), report only the definite arguments, and only
        // when a definite argument rules out every overload, to avoid
        // surfacing latent inference gaps as false positives. Arity errors
        // above are still emitted regardless.
        let in_fn_body = self.in_fn_body > 0;
        if in_fn_body && !definite_rules_out_all {
            return;
        }
        let Some(type_errors) = best_errors else {
            return;
        };
        let call_location = fn_call
            .src
            .as_ref()
            .map(|s| self.source_to_error_location(s))
            .or_else(|| self.create_error_location_for_function_call(func_name));
        // hot-std's built-ins pair a narrow form with a broad one
        // (`(...Int)`, `(...Int | Dec)`), where the broad one's mismatch
        // says it all.
        if distinct.len() > 1 && project_function {
            let mut given: Vec<String> = Vec::new();
            if let Some(piped) = piped {
                given.push(piped.to_string());
            } else if in_pipe_flow {
                given.push("_".to_string());
            }
            for (i, actual_type) in arg_types.iter().enumerate() {
                given.push(if fn_call.args[i].spread {
                    format!("...{}", actual_type)
                } else {
                    actual_type.to_string()
                });
            }
            let given = format!("({})", given.join(", "));
            let declared: Vec<String> = distinct
                .iter()
                .map(|sig| {
                    let params: Vec<String> = sig
                        .parameter_types
                        .iter()
                        .map(ToString::to_string)
                        .collect();
                    let rest = if sig.variadic { "..." } else { "" };
                    format!("({rest}{})", params.join(", "))
                })
                .collect();
            self.errors.errors.push(CompilerError::TypeMismatch {
                expected: declared.join(" or "),
                actual: given.clone(),
                var_name: None,
                message: format!(
                    "No overload of '{}' accepts {}; its overloads take {}",
                    func_name,
                    given,
                    declared.join(", ")
                ),
                location: call_location,
            });
            return;
        }
        for (i, expected_type, actual_type, definite) in type_errors {
            if in_fn_body && !definite {
                continue;
            }
            let location = i
                .and_then(|i| fn_call.args[i].src.as_ref())
                .map(|s| self.source_to_error_location(s))
                .or_else(|| call_location.clone());
            let (number, what) = match i {
                Some(i) => (i + 1 + param_offset, "argument"),
                None => (1, "piped argument"),
            };
            self.errors.errors.push(CompilerError::TypeMismatch {
                expected: expected_type.to_string(),
                actual: actual_type.to_string(),
                var_name: None,
                message: format!(
                    "Type mismatch in function '{}' {} {}: expected {}, got {}",
                    func_name, what, number, expected_type, actual_type
                ),
                location,
            });
        }
    }

    /// Walk flow expressions that may use the `var_name expr` pairing
    /// convention (e.g. `parallel|map { a 10  b 20  c add(a, 5) }`).
    ///
    /// The parser doesn't fold these into `MultipleValues` for parallel-style
    /// flows, so each token-pair lands as two adjacent `Value` entries: the
    /// first a bare `Var` reference, the second its bound value. We pair them
    /// here, infer the bound expression, and seed the inference context so
    /// subsequent expressions referencing those names get the right type.
    /// Returns the per-binding result types (or per-expression if no pairing
    /// is detected) so the caller can wrap them in a `Vec` / `Map`.
    /// Build the result type for a flow given its modifier.
    /// `default_map` is true when the flow's natural default is a Map keyed by
    /// branch name (parallel, cond-all, match-all); false when the default is
    /// a single value.
    /// `keys` are the names the results are collected under, when each
    /// result has one: the Map is then a record of known fields.
    fn flow_result_type(
        &self,
        modifier: Option<&crate::lang::ast::ResultModifier>,
        result_types: Vec<TypeExpr>,
        keys: Option<Vec<String>>,
        default_map: bool,
        deterministic_order: bool,
    ) -> TypeExpr {
        use crate::lang::ast::ResultModifier;

        let union_or_single = |types: Vec<TypeExpr>| {
            if types.len() == 1 {
                types[0].clone()
            } else if types.is_empty() {
                TypeExpr::Null
            } else {
                TypeExpr::union_from(types)
            }
        };

        let collected = |types: Vec<TypeExpr>| match keys {
            Some(keys) if !keys.is_empty() && keys.len() == types.len() => TypeExpr::Record {
                fields: Arc::new(
                    keys.into_iter()
                        .zip(types.into_iter().map(|t| match t {
                            // An arm that doesn't run leaves its name out.
                            t if deterministic_order || matches!(t, TypeExpr::Any) => t,
                            t => Self::union_with_null(vec![t, TypeExpr::Null]),
                        }))
                        .collect(),
                ),
                // A name no branch binds reads as null, as it does on a Map.
                open: true,
                type_name: None,
                nominal: false,
            },
            _ => TypeExpr::Map(Arc::new(TypeExpr::Str), Arc::new(union_or_single(types))),
        };

        match modifier {
            Some(ResultModifier::Map) => collected(result_types),
            Some(ResultModifier::Vec) => TypeExpr::Vec(Arc::new(union_or_single(result_types))),
            // One takes the single final value. When arm order is
            // deterministic (serial, parallel, pipe) that is the last
            // result; when the winner is dynamic (cond-all/match-all take
            // the last *truthy/matching* arm) the honest static type is
            // the union of the possibilities.
            Some(ResultModifier::One) => {
                if deterministic_order {
                    result_types.last().cloned().unwrap_or(TypeExpr::Null)
                } else {
                    union_or_single(result_types)
                }
            }
            None => {
                if default_map {
                    collected(result_types)
                } else {
                    union_or_single(result_types)
                }
            }
        }
    }

    /// Bind `name` to `value`, of type `bound`, in the body being walked.
    /// A type declaration's name is the type and shadows nothing; any other
    /// binding is a local variable.
    fn bind_local(&mut self, name: String, value: &Value, bound: TypeExpr) {
        // A function declared in a block at the top of a namespace keeps
        // its written name, which a later block may bind to anything.
        match value {
            Value::Fn(fn_defs) => match fn_defs.as_slice() {
                [fn_def] if !fn_def.args.variadic => {
                    self.local_fixed_arities
                        .insert(name.clone(), fn_def.args.args.len());
                }
                _ => {
                    self.local_fixed_arities.remove(&name);
                }
            },
            _ if !self.local_fixed_arities.is_empty() => {
                self.local_fixed_arities.remove(&name);
            }
            _ => {}
        }
        if matches!(value, Value::TypeDef(_)) {
            self.context.add_type_name(name, bound);
        } else {
            self.context.add_variable(name, bound);
        }
    }

    fn walk_paired_bindings(&mut self, expressions: &[Value]) -> Vec<TypeExpr> {
        self.walk_named_bindings(expressions).0
    }

    /// [`Self::walk_paired_bindings`], and the names bound when every
    /// expression is one's value.
    fn walk_named_bindings(
        &mut self,
        expressions: &[Value],
    ) -> (Vec<TypeExpr>, Option<Vec<String>>) {
        let mut names = Vec::new();
        let mut result_types = Vec::new();
        let mut i = 0;
        while i < expressions.len() {
            let cur = &expressions[i];
            let next = expressions.get(i + 1);
            if let (Value::Ref(Ref::Var(var_ref)), Some(value)) = (cur, next)
                && var_ref.var.deep_path.is_none()
                && var_ref.var.deep_set.is_none()
            {
                if matches!(value, Value::Fn(_)) {
                    // The function's body can call it by name, and a
                    // mismatch in it is reported under that name.
                    self.context
                        .add_variable(var_ref.var.sym.name().to_string(), TypeExpr::Any);
                    self.nested_fn_name = Some((
                        var_ref.var.sym.name().to_string(),
                        var_ref.src.clone().or_else(|| var_ref.var.src.clone()),
                    ));
                }
                let mut inferred = self.infer_value_type(value);
                self.nested_fn_name = None;
                if let Some(annotation) = &var_ref.var.type_annotation {
                    let namespace = self.context.current_namespace.clone();
                    let constraint = self.parse_type_annotation_in(annotation, &namespace);
                    self.check_variant_result(
                        "bound as",
                        &constraint,
                        &inferred,
                        var_ref.src.as_ref().or(var_ref.var.src.as_ref()),
                    );
                } else {
                    inferred = self.untyped_binding_type(value, inferred);
                }
                let name = var_ref.var.sym.name().to_string();
                names.push(name.clone());
                self.bind_local(name, value, inferred.clone());
                result_types.push(inferred);
                i += 2;
                continue;
            }
            result_types.push(self.infer_value_type(cur));
            i += 1;
        }
        let all_named = names.len() == result_types.len();
        (result_types, all_named.then_some(names))
    }

    /// The names a `cond` flow's arms collect their results under, when
    /// every arm has one.
    fn arm_names(arms: &[Value]) -> Option<Vec<String>> {
        arms.iter()
            .map(|arm| match arm {
                Value::Cond(Some(label), _, _) => Some(label.clone()),
                _ => None,
            })
            .collect()
    }

    /// Infer the type of a flow expression
    fn infer_flow_type(&mut self, flow: &Flow) -> TypeExpr {
        if flow.expressions.is_empty() {
            return TypeExpr::Null;
        }

        match flow.flow_type {
            FlowType::Serial => {
                // An explicit All<...> shape collects the body's bindings.
                if flow.result_modifier.is_some() {
                    let (result_types, names) = self.walk_named_bindings(&flow.expressions);
                    return self.flow_result_type(
                        flow.result_modifier.as_ref(),
                        result_types,
                        names,
                        false,
                        true,
                    );
                }
                // Walk every expression so calls earlier in the body are type-checked,
                // not just whichever happens to be the return value. A binding
                // the parser leaves unfolded (`a m |> f()`) arrives as a bare
                // `Var` and its value, which the runtime binds as a pair.
                let dropped = &flow.expressions[..flow.expressions.len() - 1];
                for (i, statement) in dropped.iter().enumerate() {
                    let bound = i > 0 && matches!(dropped[i - 1], Value::Ref(Ref::Var(_)));
                    if !bound {
                        self.warn_function_never_called(statement, None);
                    }
                }
                self.walk_paired_bindings(&flow.expressions)
                    .pop()
                    .unwrap_or(TypeExpr::Null)
            }
            FlowType::Parallel => {
                // Parallel flow bodies pair consecutive expressions as
                // `var_name expr` bindings (e.g. `a 10  b 20  c add(a, 5)`).
                // Walking them with `pair_bind` keeps later expressions in
                // the body able to type-check against earlier bindings.
                let (result_types, names) = self.walk_named_bindings(&flow.expressions);
                self.flow_result_type(
                    flow.result_modifier.as_ref(),
                    result_types,
                    names,
                    true,
                    true,
                )
            }
            FlowType::Cond => {
                // Conditional flow returns a union of its arms' result
                // types. Each expression is an arm (`pred => body`).
                // An arm runs when no arm above it did, so what their
                // conditions test is known not to hold there.
                let mut narrowed = Vec::new();
                let result_types: Vec<TypeExpr> = flow
                    .expressions
                    .iter()
                    .map(|expr| {
                        let arm_type = self.infer_value_type(expr);
                        if let Value::Cond(_, predicate, _) = expr {
                            self.narrow(predicate, false, &mut narrowed);
                        }
                        arm_type
                    })
                    .collect();
                self.widen(narrowed);

                if flow.result_modifier.is_some() {
                    return self.flow_result_type(
                        flow.result_modifier.as_ref(),
                        result_types,
                        Self::arm_names(&flow.expressions),
                        false,
                        false,
                    );
                }
                // A default arm (`=> body`) always runs when no earlier arm
                // does, so the flow is never null on its account.
                let has_default = flow.expressions.iter().any(|expr| {
                    matches!(expr, Value::Cond(_, predicate, _)
                        if matches!(**predicate, Value::Val(Val::Bool(true), None)))
                });
                match result_types.len() {
                    0 => TypeExpr::Null,
                    1 if has_default => result_types[0].clone(),
                    1 => TypeExpr::Optional(Arc::new(result_types[0].clone())),
                    _ => Self::union_of_arms(result_types),
                }
            }
            FlowType::CondAll => {
                // CondAll runs every truthy branch and collects to a Map by
                // default; All<Vec> collects into a Vec and a plain
                // annotation (One) takes the last truthy branch's value.
                let result_types: Vec<TypeExpr> = flow
                    .expressions
                    .iter()
                    .map(|expr| self.infer_value_type(expr))
                    .collect();

                self.flow_result_type(
                    flow.result_modifier.as_ref(),
                    result_types,
                    Self::arm_names(&flow.expressions),
                    true,
                    false,
                )
            }
            FlowType::Pipe => {
                // Pipe flow returns the type of the last expression in the chain
                // For each expression after the first, the piped value is prepended as an argument
                // We need to set in_pipe_flow flag so arity checks account for the extra argument

                // Process first expression (initial value) without pipe context
                let mut last_type = if let Some(first_expr) = flow.expressions.first() {
                    self.infer_value_type(first_expr)
                } else {
                    TypeExpr::Null
                };

                // Process remaining expressions with pipe context
                let mut stage_types = vec![last_type.clone()];
                let mut head = flow.expressions.first().filter(|first| {
                    Self::is_literal_argument(first) || matches!(first, Value::Val(Val::Null, _))
                });
                self.in_pipe_flow = true;
                for expr in flow.expressions.iter().skip(1) {
                    self.piped_type = Some(last_type.clone());
                    self.piped_head = head.take().cloned();
                    // A function named or written as a stage is called with
                    // the piped value: `x |> (n) { add(n, 1) }`.
                    last_type = match (expr, self.infer_value_type(expr)) {
                        (Value::Lambda(_) | Value::Ref(_), TypeExpr::Function(_, returned)) => {
                            Arc::unwrap_or_clone(returned)
                        }
                        (Value::Ref(_), TypeExpr::Named(name))
                            if Self::short_type_name(&name) == "Fn" =>
                        {
                            TypeExpr::Any
                        }
                        (_, stage_type) => stage_type,
                    };
                    self.piped_type = None;
                    self.piped_head = None;
                    stage_types.push(last_type.clone());
                }
                self.in_pipe_flow = false;

                // An explicit All<...> shape collects every stage's result;
                // the default is the final piped value.
                if flow.result_modifier.is_some() {
                    return self.flow_result_type(
                        flow.result_modifier.as_ref(),
                        stage_types,
                        None,
                        false,
                        true,
                    );
                }
                last_type
            }
            // Handle short form flows
            FlowType::SerialShort => {
                if flow.result_modifier.is_some() {
                    let (result_types, names) = self.walk_named_bindings(&flow.expressions);
                    return self.flow_result_type(
                        flow.result_modifier.as_ref(),
                        result_types,
                        names,
                        false,
                        true,
                    );
                }
                let mut last_type = TypeExpr::Null;
                for expr in &flow.expressions {
                    last_type = self.infer_value_type(expr);
                }
                last_type
            }
            FlowType::ParallelShort => {
                let (result_types, names) = self.walk_named_bindings(&flow.expressions);
                self.flow_result_type(
                    flow.result_modifier.as_ref(),
                    result_types,
                    names,
                    true,
                    true,
                )
            }
            FlowType::CondShort => {
                let result_types: Vec<TypeExpr> = flow
                    .expressions
                    .iter()
                    .skip(1)
                    .map(|expr| self.infer_value_type(expr))
                    .collect();
                if flow.result_modifier.is_some() {
                    return self.flow_result_type(
                        flow.result_modifier.as_ref(),
                        result_types,
                        None,
                        false,
                        false,
                    );
                }
                TypeExpr::Optional(Arc::new(Self::union_of_arms(result_types)))
            }
            FlowType::CondAllShort => {
                let result_types: Vec<TypeExpr> = flow
                    .expressions
                    .iter()
                    .map(|expr| self.infer_value_type(expr))
                    .collect();
                self.flow_result_type(
                    flow.result_modifier.as_ref(),
                    result_types,
                    None,
                    true,
                    false,
                )
            }
            // Match flows are similar to Cond flows for typing
            FlowType::Match | FlowType::MatchShort => {
                self.check_arm_variants(Self::flow_arms(flow));
                let result_types = self.infer_flow_arm_bodies(flow);
                self.check_match_exhaustiveness(flow);
                if flow.result_modifier.is_some() {
                    return self.flow_result_type(
                        flow.result_modifier.as_ref(),
                        result_types,
                        None,
                        false,
                        false,
                    );
                }
                if result_types.is_empty() {
                    TypeExpr::Null
                } else if result_types.len() == 1 {
                    TypeExpr::Optional(Arc::new(result_types[0].clone()))
                } else {
                    Self::union_of_arms(result_types)
                }
            }
            FlowType::MatchAll | FlowType::MatchAllShort => {
                self.check_arm_variants(Self::flow_arms(flow));
                let result_types = self.infer_flow_arm_bodies(flow);
                self.flow_result_type(
                    flow.result_modifier.as_ref(),
                    result_types,
                    None,
                    true,
                    false,
                )
            }
        }
    }

    /// Walk the arm bodies of a `fn match` / `fn match-all` body as a
    /// standalone `match` walks its arms, with the function's first
    /// parameter (the top of `match_subject_stack`) as the matched name.
    fn infer_flow_arm_bodies(&mut self, flow: &Flow) -> Vec<TypeExpr> {
        let subject = self.match_subject_stack.last().and_then(|s| s.name.clone());
        let arms: Vec<&MatchArm> = Self::flow_arms(flow).collect();
        let first_match = matches!(flow.flow_type, FlowType::Match | FlowType::MatchShort);
        let held = self.arm_subject_types(subject.as_deref(), &arms, first_match);
        arms.into_iter()
            .zip(held)
            .map(|(arm, held)| self.infer_match_arm_body(arm, subject.as_deref(), held))
            .collect()
    }
}

/// How many steps one comparison of two types takes before it gives up and
/// finds them compatible. Only aliases nested some twenty levels deep, each
/// naming the last one twice, come near it.
const MAX_COMPARE_STEPS: u32 = 200_000;

/// How many nodes of a type a message shows. Nested aliases expand to
/// types far larger than anything worth reading.
const SHOWN_TYPE_NODES: usize = 400;

impl TypeExpr {
    /// Append the type as a message shows it, spending `left` on its nodes
    /// and writing `...` for the rest.
    fn show(&self, out: &mut String, left: &mut usize) {
        let Some(rest) = left.checked_sub(1) else {
            out.push_str("...");
            return;
        };
        *left = rest;
        let list = |types: &[TypeExpr], left: &mut usize| {
            types
                .iter()
                .map(|t| {
                    let mut shown = String::new();
                    t.show(&mut shown, left);
                    shown
                })
                .collect::<Vec<_>>()
        };
        match self {
            TypeExpr::Int => out.push_str("Int"),
            TypeExpr::Dec => out.push_str("Dec"),
            TypeExpr::Str => out.push_str("Str"),
            TypeExpr::Bool => out.push_str("Bool"),
            TypeExpr::Vec(inner) => {
                out.push_str("Vec<");
                inner.show(out, left);
                out.push('>');
            }
            TypeExpr::Map(key, value) => {
                out.push_str("Map<");
                key.show(out, left);
                out.push_str(", ");
                value.show(out, left);
                out.push('>');
            }
            TypeExpr::Bytes => out.push_str("Bytes"),
            TypeExpr::Byte => out.push_str("Byte"),
            TypeExpr::Null => out.push_str("Null"),
            TypeExpr::Literal(lit) => out.push_str(&lit.to_string()),
            TypeExpr::Any => out.push_str("Any"),
            TypeExpr::Never => out.push_str("Never"),
            TypeExpr::Optional(inner) => {
                inner.show(out, left);
                out.push('?');
            }
            TypeExpr::Union(types) => {
                // Members that read the same are written once.
                let mut seen = AHashSet::new();
                let mut members = list(types, left);
                members.retain(|member| seen.insert(member.clone()));
                out.push_str(&members.join(" | "));
            }
            TypeExpr::Function(params, return_type) => {
                out.push('(');
                out.push_str(&list(params, left).join(", "));
                out.push_str(") -> ");
                return_type.show(out, left);
            }
            TypeExpr::Record {
                type_name: Some(name),
                nominal: true,
                ..
            } => out.push_str(name),
            TypeExpr::Record { fields, open, .. } => {
                let mut fields: Vec<(&String, &TypeExpr)> = fields.iter().collect();
                fields.sort_by_key(|(name, _)| *name);
                let mut shown: Vec<String> = fields
                    .into_iter()
                    .map(|(name, field_type)| {
                        let mut field = format!("{name}: ");
                        field_type.show(&mut field, left);
                        field
                    })
                    .collect();
                if *open {
                    shown.push("...".to_string());
                }
                out.push('{');
                out.push_str(&shown.join(", "));
                out.push('}');
            }
            TypeExpr::Named(name) => out.push_str(name),
            TypeExpr::Generic(name, params) => {
                out.push_str(name);
                out.push('<');
                out.push_str(&list(params, left).join(", "));
                out.push('>');
            }
            TypeExpr::Lazy(inner) => {
                out.push_str("lazy ");
                inner.show(out, left);
            }
            TypeExpr::Variadic(inner) => {
                out.push_str("...");
                inner.show(out, left);
            }
            TypeExpr::Namespace(ns) => out.push_str(ns),
            TypeExpr::TypeRef(type_ref) => {
                out.push('&');
                out.push_str(type_ref);
            }
            TypeExpr::Newtype(_, base) => base.show(out, left),
        }
    }
}

impl std::fmt::Display for TypeExpr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut shown = String::new();
        let mut left = SHOWN_TYPE_NODES;
        self.show(&mut shown, &mut left);
        f.write_str(&shown)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_val_type_inference() {
        let checker = TypeChecker::new();

        assert_eq!(checker.infer_val_type(&Val::Int(42)), TypeExpr::Int);
        assert_eq!(checker.infer_val_type(&Val::from("hello")), TypeExpr::Str);
        assert_eq!(checker.infer_val_type(&Val::Bool(true)), TypeExpr::Bool);
        assert_eq!(checker.infer_val_type(&Val::Null), TypeExpr::Null);
    }

    #[test]
    fn test_type_compatibility() {
        let checker = TypeChecker::new();

        // Any is compatible with everything
        assert!(checker.types_are_compatible(&TypeExpr::Any, &TypeExpr::Int));
        assert!(checker.types_are_compatible(&TypeExpr::Int, &TypeExpr::Any));

        // Exact matches
        assert!(checker.types_are_compatible(&TypeExpr::Int, &TypeExpr::Int));
        assert!(checker.types_are_compatible(&TypeExpr::Str, &TypeExpr::Str));

        // Numeric compatibility
        assert!(checker.types_are_compatible(&TypeExpr::Dec, &TypeExpr::Int));
        assert!(!checker.types_are_compatible(&TypeExpr::Int, &TypeExpr::Dec));

        // Optional types
        let optional_int = TypeExpr::Optional(Arc::new(TypeExpr::Int));
        assert!(checker.types_are_compatible(&optional_int, &TypeExpr::Int));
        assert!(checker.types_are_compatible(&optional_int, &TypeExpr::Null));
    }

    #[test]
    fn test_literal_type_compatibility() {
        let checker = TypeChecker::new();

        // Literal types match if values are equal
        let apple = TypeExpr::Literal(LiteralType::Str("apple".to_string()));
        let apple2 = TypeExpr::Literal(LiteralType::Str("apple".to_string()));
        let banana = TypeExpr::Literal(LiteralType::Str("banana".to_string()));

        assert!(checker.types_are_compatible(&apple, &apple2));
        assert!(!checker.types_are_compatible(&apple, &banana));

        // Literal types are subtypes of their base types
        assert!(checker.types_are_compatible(&TypeExpr::Str, &apple));
        assert!(checker.types_are_compatible(&TypeExpr::Str, &banana));

        let forty_two = TypeExpr::Literal(LiteralType::Int(42));
        assert!(checker.types_are_compatible(&TypeExpr::Int, &forty_two));
        assert!(checker.types_are_compatible(&TypeExpr::Dec, &forty_two)); // Int literal compatible with Dec

        let pi = TypeExpr::Literal(LiteralType::Dec("3.14".to_string()));
        assert!(checker.types_are_compatible(&TypeExpr::Dec, &pi));
        assert!(!checker.types_are_compatible(&TypeExpr::Int, &pi)); // Dec literal not compatible with Int

        let true_lit = TypeExpr::Literal(LiteralType::Bool(true));
        let false_lit = TypeExpr::Literal(LiteralType::Bool(false));
        assert!(checker.types_are_compatible(&TypeExpr::Bool, &true_lit));
        assert!(checker.types_are_compatible(&TypeExpr::Bool, &false_lit));
        assert!(!checker.types_are_compatible(&true_lit, &false_lit));

        let null_lit = TypeExpr::Literal(LiteralType::Null);
        assert!(checker.types_are_compatible(&TypeExpr::Null, &null_lit));
    }

    #[test]
    fn test_literal_union_types() {
        let checker = TypeChecker::new();

        // Union of literals (e.g., "apple" | "banana" | "orange")
        let apple = TypeExpr::Literal(LiteralType::Str("apple".to_string()));
        let banana = TypeExpr::Literal(LiteralType::Str("banana".to_string()));
        let orange = TypeExpr::Literal(LiteralType::Str("orange".to_string()));
        let grape = TypeExpr::Literal(LiteralType::Str("grape".to_string()));

        let fruit_union = TypeExpr::union_from(vec![apple.clone(), banana.clone(), orange.clone()]);

        // Literal in union is compatible
        assert!(checker.types_are_compatible(&fruit_union, &apple));
        assert!(checker.types_are_compatible(&fruit_union, &banana));
        assert!(checker.types_are_compatible(&fruit_union, &orange));

        // Literal not in union is not compatible
        assert!(!checker.types_are_compatible(&fruit_union, &grape));

        // Mixed union with literals and base types
        let mixed_union = TypeExpr::union_from(vec![
            TypeExpr::Literal(LiteralType::Str("invalid".to_string())),
            TypeExpr::Int,
        ]);

        let invalid = TypeExpr::Literal(LiteralType::Str("invalid".to_string()));
        assert!(checker.types_are_compatible(&mixed_union, &invalid));
        assert!(checker.types_are_compatible(&mixed_union, &TypeExpr::Int));
        // Str is accepted because the literal "invalid" widens to Str at the
        // call site - we cannot statically prove the runtime string value.
        assert!(checker.types_are_compatible(&mixed_union, &TypeExpr::Str));
    }

    #[test]
    fn test_duplicate_arrow_short_name_emits_ambiguous_error() {
        use crate::lang::errors::CompilerError;
        use crate::lang::parser::parse_hot;

        // Two arrows with the same short-name (source, target) pair must
        // surface an `AmbiguousTypeImplementation` (`ambiguous-type-implementation`), citing both
        // declarations. The variant target form here exercises the dotted
        // target name machinery introduced in Stage 1/2.
        let source = r#"
        Triangle type { base: Dec, height: Dec }
        Shape enum open { }
        Triangle -> Shape.Tri
        Triangle -> Shape.Tri
        "#;
        let program = parse_hot(source).expect("parse");
        let mut checker = TypeChecker::new();
        let result = checker.check_program(&program);

        // The check must fail and the error must specifically be the
        // duplicate-arrow diagnostic — not a generic missing-type error.
        assert!(result.is_err(), "expected duplicate-arrow error");
        let errors = result.unwrap_err();
        let has_ambiguous = errors.errors.iter().any(|e| {
            matches!(
                e,
                CompilerError::AmbiguousTypeImplementation {
                    source_type, target_type, ..
                } if source_type == "Triangle" && target_type == "Shape.Tri"
            )
        });
        assert!(
            has_ambiguous,
            "expected AmbiguousTypeImplementation for Triangle -> Shape.Tri, got: {:?}",
            errors.errors
        );
    }

    #[test]
    fn test_flow_shape_inference_honors_result_modifiers() {
        use crate::lang::parser::parse_hot;

        // Inferred flow types must match the 2.6 runtime shapes: collect-all
        // flows default to Map, All<Vec> collects into a Vec, and a plain
        // annotation takes the single value (last binding on parallel; a
        // union of branch values when the winning arm is dynamic).
        type ShapeCheck = Box<dyn Fn(&TypeExpr) -> bool>;
        // Branches with names give the fields they are.
        fn collects_a_map(t: &TypeExpr) -> bool {
            matches!(
                t,
                TypeExpr::Map(_, _) | TypeExpr::Record { nominal: false, .. }
            )
        }
        let cases: Vec<(&str, ShapeCheck)> = vec![
            (
                "x cond-all {\n    true => a { 1 }\n    true => b { 2 }\n}",
                Box::new(collects_a_map),
            ),
            (
                "x: All<Vec> cond-all {\n    true => a { 1 }\n    true => b { 2 }\n}",
                Box::new(|t| matches!(t, TypeExpr::Vec(_))),
            ),
            (
                "x: Int cond-all {\n    true => a { 1 }\n    true => b { 2 }\n}",
                Box::new(|t| !collects_a_map(t) && !matches!(t, TypeExpr::Vec(_))),
            ),
            (
                "x: All<Map> serial {\n    a 1\n    b 2\n}",
                Box::new(collects_a_map),
            ),
            (
                "x: All<Vec> 5 |> add(2)",
                Box::new(|t| matches!(t, TypeExpr::Vec(_))),
            ),
            (
                "x: Str parallel {\n    a 1\n    b \"s\"\n}",
                Box::new(|t| matches!(t, TypeExpr::Str)),
            ),
        ];

        for (src, expect) in cases {
            let program = parse_hot(src).expect(src);
            let mut checker = TypeChecker::new();
            let _ = checker.check_program(&program);
            let ns = &program.namespaces[&crate::lang::ast::NsPath::new()];
            let (_, value) = ns
                .scope
                .vars
                .iter()
                .find(|(var, _)| var.sym.name() == "x")
                .expect("x should exist");
            let inferred = checker.infer_value_type_for_lsp(value);
            assert!(
                expect(&inferred),
                "unexpected inferred shape for {:?}: {}",
                src,
                inferred
            );
        }
    }

    #[test]
    fn test_deprecated_call_emits_warning_not_error() {
        use crate::lang::errors::CompilerError;
        use crate::lang::parser::parse_hot;

        // A `core: true` deprecated function is auto-imported, mirroring how
        // `::hot::lang/try-call` resolves from a bare `try-call(...)` call.
        let source = r#"
        old-fn meta { core: true, deprecated: true } fn (): Int { 1 }
        caller fn (): Int { old-fn() }
        "#;
        let program = parse_hot(source).expect("parse");
        let mut checker = TypeChecker::new();
        let result = checker.check_program(&program);

        // Deprecation is a warning: it must never fail the check.
        assert!(
            result.is_ok(),
            "deprecated usage must not fail compilation: {:?}",
            result
        );
        let has_warning = checker.errors.warnings.iter().any(|w| {
            matches!(
                w,
                CompilerError::DeprecatedUsage { name, note, .. }
                    if name.contains("old-fn") && note.is_none()
            )
        });
        assert!(
            has_warning,
            "expected DeprecatedUsage warning, got: {:?}",
            checker.errors.warnings
        );
    }

    #[test]
    fn test_local_callee_shadows_function_signature() {
        use crate::lang::errors::CompilerError;
        use crate::lang::parser::parse_hot;

        // `g(x)` in `use-g` calls the `g` parameter, so the two-arity
        // namespace `g` must not produce an arity mismatch there; `caller`
        // has no such local and keeps the diagnostic.
        let source = r#"
        ::t ns
        g fn (a: Int, b: Int): Int { add(a, b) }
        use-g fn (x: Int, g: Fn): Any { g(x) }
        caller fn (x: Int): Int { g(x) }
        "#;
        let program = parse_hot(source).expect("parse");
        let mut checker = TypeChecker::new();
        let _ = checker.check_program(&program);

        let arity_errors = checker
            .errors
            .errors
            .iter()
            .filter(|e| matches!(e, CompilerError::ArityMismatch { .. }))
            .count();
        assert_eq!(
            arity_errors, 1,
            "only `caller` should mismatch, got: {:?}",
            checker.errors.errors
        );
    }

    /// The arity mismatches `source` is reported for.
    fn arity_mismatches(source: &str) -> usize {
        use crate::lang::errors::CompilerError;
        let program = crate::lang::parser::parse_hot(source).expect("parse");
        let mut checker = TypeChecker::new();
        let _ = checker.check_program(&program);
        checker
            .errors
            .errors
            .iter()
            .filter(|e| matches!(e, CompilerError::ArityMismatch { .. }))
            .count()
    }

    #[test]
    fn calls_inside_literals_are_checked() {
        // A literal's entries are boxed expressions, which were never
        // walked: each of these passed `hot check` and failed when run.
        let source = r#"
        ::t ns
        f fn (x: Int): Int { x }
        in-map fn (): Any { {a: f(1, 2, 3)} }
        in-vec fn (): Any { [f(1, 2, 3)] }
        in-spread fn (base: Map): Any { {...base, a: f(1, 2, 3)} }
        nested fn (): Any { {a: [{b: f(1, 2, 3)}]} }
        fine fn (): Any { {a: f(1), b: [f(2)]} }
        "#;
        assert_eq!(arity_mismatches(source), 4);
    }

    #[test]
    fn calls_into_a_later_namespace_are_checked() {
        // Signatures were registered as each namespace was checked, so a
        // call into one checked later was skipped. Both orders report now.
        let caller_first = r#"
        ::a ns
        call-b fn (): Int { ::b/fb(1, 2, 3) }

        ::b ns
        fb fn (x: Int): Int { x }
        "#;
        let callee_first = r#"
        ::b ns
        fb fn (x: Int): Int { x }

        ::a ns
        call-b fn (): Int { ::b/fb(1, 2, 3) }
        "#;
        assert_eq!(arity_mismatches(caller_first), 1);
        assert_eq!(arity_mismatches(callee_first), 1);
    }

    #[test]
    fn test_body_literal_argument_mismatch_is_error() {
        use crate::lang::errors::CompilerError;
        use crate::lang::parser::parse_hot;

        // A literal argument has an exact type, so a body reports it as the
        // top level does: in a fn body, in a lambda body, and against a
        // user-defined signature.
        let source = r#"
        ::t ns
        takes-int fn (n: Int): Int { n }
        body-mismatch fn (): Int { add("a", 1) }
        lambda-mismatch fn (xs: Vec): Vec { map(xs, (x) { add(x, true) }) }
        user-mismatch fn (): Int { takes-int("a") }
        "#;
        let program = parse_hot(source).expect("parse");
        let mut checker = TypeChecker::new();
        let _ = checker.check_program(&program);

        let mut funcs: Vec<&str> = checker
            .errors
            .errors
            .iter()
            .filter_map(|e| match e {
                CompilerError::TypeMismatch { message, .. } => Some(message.as_str()),
                _ => None,
            })
            .filter_map(|m| m.split('\'').nth(1))
            .collect();
        funcs.sort();
        assert_eq!(
            funcs,
            vec!["add", "add", "takes-int"],
            "got: {:?}",
            checker.errors.errors
        );
    }

    #[test]
    fn test_body_mismatch_stays_quiet_without_literal_proof() {
        use crate::lang::parser::parse_hot;

        // Bodies still trust the argument unless a literal proves the call
        // wrong: `Any` and untyped parameters, untyped call results, values
        // bound to a name, and `null` (which the runtime accepts for a
        // parameter not marked `?`) are not errors. Nor is a literal that
        // only some overloads reject, when the others fail on an inferred
        // argument instead.
        let source = r#"
        ::t ns
        takes-int fn (n: Int): Int { n }
        two-ways fn (a: Str, b: Str): Int { 0 }, (a: Int, b: Int): Int { a }
        untyped fn () { "x" }
        any-arg fn (v: Any): Int { add(v, 1) }
        untyped-arg fn (v): Int { add(v, 1) }
        untyped-result fn (): Int { add(untyped(), 1) }
        bound fn (): Int {
            s "a"
            takes-int(s)
        }
        null-arg fn (): Int { takes-int(null) }
        overload fn (): Int {
            s "a"
            two-ways(s, 1)
        }
        "#;
        let program = parse_hot(source).expect("parse");
        let mut checker = TypeChecker::new();
        let result = checker.check_program(&program);
        assert!(result.is_ok(), "no errors expected: {:?}", result);
    }

    #[test]
    fn test_annotation_mismatch_warns_on_definite_conflict() {
        use crate::lang::errors::CompilerError;
        use crate::lang::parser::parse_hot;

        // Binding, collect-all single-value flow, and fn return type each
        // get the annotation-mismatch warning when both sides are definite.
        let source = r#"
        plain: Int "hello"

        flow-fn fn (): Str {
            single: Int parallel {
                a 1
                b "hello"
            }
            single
        }

        bad-return fn (): Int { "hello" }
        "#;
        let program = parse_hot(source).expect("parse");
        let mut checker = TypeChecker::new();
        let result = checker.check_program(&program);
        assert!(
            result.is_ok(),
            "annotation mismatches must warn, not fail: {:?}",
            result
        );

        let names: Vec<&str> = checker
            .errors
            .warnings
            .iter()
            .filter_map(|w| match w {
                CompilerError::AnnotationMismatch { name, .. } => Some(name.as_str()),
                _ => None,
            })
            .collect();
        for expected in ["plain", "single", "bad-return"] {
            assert!(
                names.iter().any(|n| n.contains(expected)),
                "expected annotation-mismatch for `{}`, got: {:?}",
                expected,
                checker.errors.warnings
            );
        }
    }

    #[test]
    fn test_annotation_mismatch_stays_quiet_when_uncertain_or_compatible() {
        use crate::lang::errors::CompilerError;
        use crate::lang::parser::parse_hot;

        // Compatible values, All flow-shape annotations, inference-weak
        // values (call results), and partially compatible unions must not
        // warn.
        let source = r#"
        ok-int: Int 42
        ok-dec: Dec 1

        collected fn (): Map {
            data: All<Map> parallel {
                a 1
                b 2
            }
            data
        }

        last-is-int fn (): Int {
            v: Int parallel {
                a "hello"
                b 2
            }
            v
        }

        maybe fn (flag: Bool): Str {
            branchy: Str cond {
                flag => { "yes" }
                => { "no" }
            }
            branchy
        }
        "#;
        let program = parse_hot(source).expect("parse");
        let mut checker = TypeChecker::new();
        let result = checker.check_program(&program);
        assert!(result.is_ok(), "no errors expected: {:?}", result);

        let mismatches: Vec<_> = checker
            .errors
            .warnings
            .iter()
            .filter(|w| matches!(w, CompilerError::AnnotationMismatch { .. }))
            .collect();
        assert!(
            mismatches.is_empty(),
            "expected no annotation-mismatch warnings, got: {:?}",
            mismatches
        );
    }

    #[test]
    fn test_deprecated_call_carries_custom_note() {
        use crate::lang::errors::CompilerError;
        use crate::lang::parser::parse_hot;

        let source = r#"
        old-fn meta { core: true, deprecated: "use new-fn instead" } fn (): Int { 1 }
        caller fn (): Int { old-fn() }
        "#;
        let program = parse_hot(source).expect("parse");
        let mut checker = TypeChecker::new();
        let _ = checker.check_program(&program);
        let note = checker.errors.warnings.iter().find_map(|w| match w {
            CompilerError::DeprecatedUsage { name, note, .. } if name.contains("old-fn") => {
                Some(note.clone())
            }
            _ => None,
        });
        assert_eq!(
            note,
            Some(Some("use new-fn instead".to_string())),
            "expected custom deprecation note, got: {:?}",
            checker.errors.warnings
        );
    }

    #[test]
    fn test_non_deprecated_call_emits_no_warning() {
        use crate::lang::parser::parse_hot;

        let source = r#"
        ok-fn meta { core: true } fn (): Int { 1 }
        caller fn (): Int { ok-fn() }
        "#;
        let program = parse_hot(source).expect("parse");
        let mut checker = TypeChecker::new();
        let _ = checker.check_program(&program);
        assert!(
            checker.errors.warnings.is_empty(),
            "non-deprecated call must not warn, got: {:?}",
            checker.errors.warnings
        );
    }

    #[test]
    fn test_deprecated_self_reference_emits_no_warning() {
        use crate::lang::errors::CompilerError;
        use crate::lang::parser::parse_hot;

        // A deprecated function whose own body references itself (here one
        // arity delegating to another) must not flag its own definition. This
        // mirrors the stdlib `try-call` whose 1-arg arity calls the 2-arg one;
        // otherwise the warning would surface on every project loading stdlib.
        let source = r#"
        old-fn
        meta { core: true, deprecated: true }
        fn
        (a: Int, b: Int): Int { a },
        (a: Int): Int { old-fn(a, 0) }
        "#;
        let program = parse_hot(source).expect("parse");
        let mut checker = TypeChecker::new();
        let _ = checker.check_program(&program);
        let has_warning = checker.errors.warnings.iter().any(
            |w| matches!(w, CompilerError::DeprecatedUsage { name, .. } if name.contains("old-fn")),
        );
        assert!(
            !has_warning,
            "deprecated definition's self-reference must not warn, got: {:?}",
            checker.errors.warnings
        );
    }

    #[test]
    fn test_deprecated_external_call_still_warns_after_self_guard() {
        use crate::lang::errors::CompilerError;
        use crate::lang::parser::parse_hot;

        // The self-reference guard must not suppress warnings from a *different*
        // definition calling the deprecated function.
        let source = r#"
        old-fn
        meta { core: true, deprecated: true }
        fn
        (a: Int, b: Int): Int { a },
        (a: Int): Int { old-fn(a, 0) }
        caller fn (): Int { old-fn(1) }
        "#;
        let program = parse_hot(source).expect("parse");
        let mut checker = TypeChecker::new();
        let _ = checker.check_program(&program);
        let has_warning = checker.errors.warnings.iter().any(
            |w| matches!(w, CompilerError::DeprecatedUsage { name, .. } if name.contains("old-fn")),
        );
        assert!(
            has_warning,
            "external deprecated call must still warn, got: {:?}",
            checker.errors.warnings
        );
    }

    #[test]
    fn test_open_enum_match_without_default_is_error() {
        use crate::lang::errors::CompilerError;
        use crate::lang::parser::parse_hot;

        let source = r#"
        Shape enum open { Circle, Rectangle }
        describe fn match (s: Shape): Str {
            Shape.Circle => { "circle" }
            Shape.Rectangle => { "rect" }
        }
        "#;
        let program = parse_hot(source).expect("parse");
        let mut checker = TypeChecker::new();
        let _ = checker.check_program(&program);
        let has_open_err = checker.errors.errors.iter().any(|e| {
            matches!(
                e,
                CompilerError::OpenEnumMatchMissingDefault { enum_name, .. }
                    if enum_name == "Shape"
            )
        });
        assert!(
            has_open_err,
            "expected OpenEnumMatchMissingDefault for Shape, got: {:?}",
            checker.errors.errors
        );
    }

    #[test]
    fn test_open_enum_match_with_default_is_ok() {
        use crate::lang::errors::CompilerError;
        use crate::lang::parser::parse_hot;

        let source = r#"
        Shape enum open { Circle, Rectangle }
        describe fn match (s: Shape): Str {
            Shape.Circle => { "circle" }
            Shape.Rectangle => { "rect" }
            _ => { "other" }
        }
        "#;
        let program = parse_hot(source).expect("parse");
        let mut checker = TypeChecker::new();
        let _ = checker.check_program(&program);
        let has_match_err = checker.errors.errors.iter().any(|e| {
            matches!(
                e,
                CompilerError::OpenEnumMatchMissingDefault { .. }
                    | CompilerError::NonExhaustiveMatch { .. }
            )
        });
        assert!(
            !has_match_err,
            "open-enum match with `_` arm should not error: {:?}",
            checker.errors.errors
        );
    }

    #[test]
    fn test_closed_enum_non_exhaustive_match_is_error() {
        use crate::lang::errors::CompilerError;
        use crate::lang::parser::parse_hot;

        let source = r#"
        Direction enum { Up, Down, Left, Right }
        describe fn match (d: Direction): Str {
            Direction.Up => { "up" }
            Direction.Down => { "down" }
        }
        "#;
        let program = parse_hot(source).expect("parse");
        let mut checker = TypeChecker::new();
        let _ = checker.check_program(&program);
        let has_nonexh = checker.errors.errors.iter().any(|e| {
            matches!(
                e,
                CompilerError::NonExhaustiveMatch { enum_name, missing_variants, .. }
                    if enum_name == "Direction"
                        && missing_variants.iter().any(|v| v == "Left")
                        && missing_variants.iter().any(|v| v == "Right")
            )
        });
        assert!(
            has_nonexh,
            "expected NonExhaustiveMatch citing Left/Right, got: {:?}",
            checker.errors.errors
        );
    }

    #[test]
    fn test_closed_enum_exhaustive_match_is_ok() {
        use crate::lang::errors::CompilerError;
        use crate::lang::parser::parse_hot;

        let source = r#"
        Direction enum { Up, Down, Left, Right }
        describe fn match (d: Direction): Str {
            Direction.Up => { "up" }
            Direction.Down => { "down" }
            Direction.Left => { "left" }
            Direction.Right => { "right" }
        }
        "#;
        let program = parse_hot(source).expect("parse");
        let mut checker = TypeChecker::new();
        let _ = checker.check_program(&program);
        let has_match_err = checker.errors.errors.iter().any(|e| {
            matches!(
                e,
                CompilerError::OpenEnumMatchMissingDefault { .. }
                    | CompilerError::NonExhaustiveMatch { .. }
            )
        });
        assert!(
            !has_match_err,
            "exhaustive closed-enum match should not error: {:?}",
            checker.errors.errors
        );
    }

    #[test]
    fn test_closed_enum_match_with_default_is_ok() {
        use crate::lang::errors::CompilerError;
        use crate::lang::parser::parse_hot;

        let source = r#"
        Direction enum { Up, Down, Left, Right }
        describe fn match (d: Direction): Str {
            Direction.Up => { "up" }
            _ => { "other" }
        }
        "#;
        let program = parse_hot(source).expect("parse");
        let mut checker = TypeChecker::new();
        let _ = checker.check_program(&program);
        let has_nonexh = checker
            .errors
            .errors
            .iter()
            .any(|e| matches!(e, CompilerError::NonExhaustiveMatch { .. }));
        assert!(
            !has_nonexh,
            "closed-enum match with `_` arm should not error: {:?}",
            checker.errors.errors
        );
    }

    #[test]
    fn test_fn_match_arm_body_errors_are_reported_with_location() {
        use crate::lang::errors::CompilerError;
        use crate::lang::parser::parse_hot;

        // A `fn match` / `fn match-all` arm body is checked as any fn body
        // is: a literal argument no overload accepts and a wrong-arity call
        // are errors, located at the call inside the arm.
        let source = r#"
        ::t ns
        takes-int fn (n: Int): Int { n }
        Shape enum { Circle, Square }
        describe fn match (s: Shape): Int {
            Shape.Circle => { add("a", 1) }
            Shape.Square => { 2 }
        }
        tally fn match-all (n: Int): All<Vec> {
            Int => { takes-int(n, 2) }
        }
        "#;
        let line_of = |needle: &str| {
            source
                .lines()
                .position(|l| l.contains(needle))
                .map(|i| i + 1)
                .expect("needle in source")
        };
        let program = parse_hot(source).expect("parse");
        let mut checker = TypeChecker::new();
        let _ = checker.check_program(&program);

        let located = |pred: &dyn Fn(&CompilerError) -> bool| {
            checker
                .errors
                .errors
                .iter()
                .filter(|e| pred(e))
                .map(|e| e.location().map(|l| l.line))
                .collect::<Vec<_>>()
        };
        let mismatches = located(&|e| matches!(e, CompilerError::TypeMismatch { .. }));
        assert_eq!(
            mismatches,
            vec![Some(line_of("add(\"a\", 1)"))],
            "got: {:?}",
            checker.errors.errors
        );
        let arity = located(&|e| matches!(e, CompilerError::ArityMismatch { .. }));
        assert_eq!(
            arity,
            vec![Some(line_of("takes-int(n, 2)"))],
            "got: {:?}",
            checker.errors.errors
        );
    }

    #[test]
    fn test_declared_type_refuses_a_literal_of_another_kind() {
        use crate::lang::parser::parse_hot;

        let source = r#"
        ::t ns
        Meters type Int
        Money type Dec
        Note type Str?
        Id type Str | Int
        Anything type Any
        Trip type { name: Str }
        Celsius type Dec
        Celsius type fn (text: Str): Celsius { Celsius(Dec(text)) }
        Early type fn (text: Str): Early { Early(Dec(text)) }
        Early type Dec

        bad-meters Meters("x")
        bad-note Note(5)
        bad-id Id(true)

        good-meters Meters(5)
        whole-dec Meters(5.0)
        int-as-dec Money(5)
        some-note Note("a")
        no-note Note(null)
        some-id Id(5)
        anything Anything("x")
        record Trip({name: "a"})
        custom Celsius("36.6")
        custom-first Early("36.6")
        "#;
        let program = parse_hot(source).expect("parse");
        let mut checker = TypeChecker::new();
        let _ = checker.check_program(&program);

        let mut mismatches = checker
            .errors
            .errors
            .iter()
            .filter_map(|e| match e {
                CompilerError::TypeMismatch { message, .. } => Some(message.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>();
        mismatches.sort();
        assert_eq!(
            mismatches,
            vec![
                "Type mismatch in constructor of 'Id': expected Str | Int, got Bool",
                "Type mismatch in constructor of 'Meters': expected Int, got Str",
                "Type mismatch in constructor of 'Note': expected Str?, got Int",
            ],
            "got: {:?}",
            checker.errors.errors
        );
    }

    #[test]
    fn test_fn_match_arm_bindings_check_clean() {
        use crate::lang::parser::parse_hot;

        // Each arm sees the function's parameters and its own bindings: a
        // payload binding, a record payload read through the matched
        // parameter, and a binding whose type the pattern doesn't tell,
        // which shadows the function of the same name.
        let source = r#"
        ::t ns
        takes-one fn (x: Int): Int { x }
        Circle type { radius: Dec }
        Shape enum { Round(Circle), Dot }
        Reply enum { Steps(Vec), Declined(Str), Pending }
        area fn match (s: Shape): Dec {
            Shape.Round => { mul(s.radius, s.radius) }
            Shape.Dot => { 0.0 }
        }
        summarize fn match (r: Reply, prefix: Str): Str {
            Reply.Steps (steps) => { `${prefix}${steps}` }
            Reply.Declined (why) => { `${prefix}${why}` }
            Reply.Pending => { prefix }
        }
        call-it fn match (v: Any, n: Int): Any {
            Int (i) => { add(i, n) }
            Any (takes-one) => { takes-one(n, n) }
        }
        "#;
        let program = parse_hot(source).expect("parse");
        let mut checker = TypeChecker::new();
        let result = checker.check_program(&program);
        assert!(result.is_ok(), "no errors expected: {:?}", result);
        assert!(
            checker.errors.warnings.is_empty(),
            "no warnings expected: {:?}",
            checker.errors.warnings
        );
    }

    /// Exhaustiveness errors from checking `source`, rendered as
    /// `(type name, missing members)` pairs.
    fn literal_union_match_errors(source: &str) -> Vec<(String, Vec<String>)> {
        use crate::lang::errors::CompilerError;
        use crate::lang::parser::parse_hot;

        let program = parse_hot(source).expect("parse");
        let mut checker = TypeChecker::new();
        let _ = checker.check_program(&program);
        checker
            .errors
            .errors
            .iter()
            .filter_map(|e| match e {
                CompilerError::NonExhaustiveMatch {
                    enum_name,
                    missing_variants,
                    ..
                } => Some((enum_name.clone(), missing_variants.clone())),
                CompilerError::OpenEnumMatchMissingDefault { enum_name, .. } => {
                    Some((enum_name.clone(), Vec::new()))
                }
                _ => None,
            })
            .collect()
    }

    #[test]
    fn test_closed_literal_union_non_exhaustive_match_is_error() {
        let errors = literal_union_match_errors(
            r#"
        ::ep::b ns
        Severity type "low" | "medium" | "high"
        rate fn match (s: Severity): Int {
            "low" => { 1 }
            "high" => { 3 }
        }
        "#,
        );
        assert_eq!(
            errors,
            vec![("Severity".to_string(), vec![r#""medium""#.to_string()])],
        );
    }

    #[test]
    fn test_closed_literal_union_non_exhaustive_message_names_values() {
        use crate::lang::errors::CompilerError;
        use crate::lang::parser::parse_hot;

        let program = parse_hot(
            r#"
        DiceRoll type 1 | 2 | 3
        name fn match (d: DiceRoll): Str {
            1 => { "one" }
        }
        "#,
        )
        .expect("parse");
        let mut checker = TypeChecker::new();
        let _ = checker.check_program(&program);
        let messages: Vec<String> = checker
            .errors
            .errors
            .iter()
            .filter(|e| matches!(e, CompilerError::NonExhaustiveMatch { .. }))
            .map(|e| e.to_string())
            .collect();
        assert_eq!(messages.len(), 1, "{:?}", checker.errors.errors);
        assert!(
            messages[0].ends_with("non-exhaustive `match` on `DiceRoll`: missing `2`, `3`"),
            "{}",
            messages[0]
        );
    }

    #[test]
    fn test_closed_literal_union_covered_match_is_ok() {
        for arms in [
            r#""low" => { 1 }  "medium" => { 2 }  "high" => { 3 }"#,
            r#""low" => { 1 }  _ => { 0 }"#,
            r#""low" => { 1 }  => { 0 }"#,
            r#""low" => { 1 }  Any => { 0 }"#,
            r#""low" | "medium" | "high" => { 1 }"#,
            r#""low" => { 1 }  "medium" | "high" => { 2 }"#,
            r#"Severity => { 1 }"#,
            r#"Str => { 1 }"#,
        ] {
            let source = format!(
                "Severity type \"low\" | \"medium\" | \"high\"\n\
                 rate fn match (s: Severity): Int {{\n{}\n}}\n",
                arms.replace("  ", "\n")
            );
            let errors = literal_union_match_errors(&source);
            assert!(errors.is_empty(), "arms {:?} gave {:?}", arms, errors);
        }
    }

    #[test]
    fn test_optional_literal_union_match_needs_null_arm() {
        let errors = literal_union_match_errors(
            r#"
        Severity type "low" | "high"
        rate fn match (s: Severity?): Int {
            "low" => { 1 }
            "high" => { 3 }
        }
        "#,
        );
        assert_eq!(
            errors,
            vec![("Severity?".to_string(), vec!["null".to_string()])],
        );

        let errors = literal_union_match_errors(
            r#"
        Severity type "low" | "high"
        rate fn match (s: Severity?): Int {
            "low" | "high" => { 1 }
            null => { 0 }
        }
        "#,
        );
        assert!(errors.is_empty(), "{:?}", errors);
    }

    #[test]
    fn test_standalone_match_on_closed_literal_union_is_checked() {
        let errors = literal_union_match_errors(
            r#"
        Severity type "low" | "medium" | "high"
        rate fn (s: Severity): Int {
            match s {
                "low" => { 1 }
            }
        }
        "#,
        );
        assert_eq!(
            errors,
            vec![(
                "Severity".to_string(),
                vec![r#""medium""#.to_string(), r#""high""#.to_string()]
            )],
        );
    }

    /// Arms naming `Result` match the subject as a Result: `Result` or
    /// `Result.Ok` takes every Ok, so a typed binding, a `fn match`
    /// parameter or a call has nothing left to cover. The first two were
    /// flagged as missing every member.
    #[test]
    fn test_match_taking_every_ok_is_not_checked_against_the_value_type() {
        for arms in [
            "Result.Ok => { 1 }\n Result.Err => { 0 }",
            "Result.Ok => { 1 }",
            "Result => { 1 }",
            "Result.Err | Result.Ok => { 1 }",
            "\"a\" => { 2 }\n Result.Ok => { 1 }",
        ] {
            let errors = literal_union_match_errors(&format!(
                r#"
            S type "a" | "b" | "c"
            Dir enum {{ Up, Down }}
            get-s fn (x: Str): S {{ "a" }}
            get-dir fn (x: Str): Dir {{ Dir.Up }}
            by-binding fn (x: Str): Int {{
                s: S get-s(x)
                match s {{
                    {arms}
                }}
            }}
            by-param fn match (s: S): Int {{
                {arms}
            }}
            by-enum fn (x: Str): Int {{
                d: Dir get-dir(x)
                match d {{
                    {arms}
                }}
            }}
            by-call fn (x: Str): Int {{
                match get-s(x) {{
                    {arms}
                }}
            }}
            "#
            ));
            assert_eq!(errors, Vec::new(), "arms: {arms}");
        }
    }

    /// A `Result.Err` arm covers no value of the subject's type, so the other
    /// arms must still cover it: they match the value an `Ok` holds.
    #[test]
    fn test_match_with_err_arm_still_covers_the_value_type() {
        let errors = literal_union_match_errors(
            r#"
        S type "a" | "b" | "c"
        Dir enum { Up, Err }
        get-s fn (x: Str): S { "a" }
        get-dir fn (x: Str): Dir { Dir.Up }
        by-binding fn (x: Str): Int {
            s: S get-s(x)
            match s {
                Result.Err => { 0 }
                "a" | "b" => { 1 }
            }
        }
        by-param fn match (s: S): Int {
            Result.Err | "a" => { 0 }
        }
        by-enum fn (x: Str): Int {
            d: Dir get-dir(x)
            match d {
                Result.Err => { 0 }
                Dir.Up => { 1 }
            }
        }
        by-call fn (x: Str): Int {
            match get-s(x) {
                Result.Err => { 0 }
                "b" | "c" => { 1 }
            }
        }
        "#,
        );
        assert_eq!(
            errors,
            vec![
                ("S".to_string(), vec![r#""c""#.to_string()]),
                (
                    "S".to_string(),
                    vec![r#""b""#.to_string(), r#""c""#.to_string()]
                ),
                ("Dir".to_string(), vec!["Err".to_string()]),
                ("S".to_string(), vec![r#""a""#.to_string()]),
            ],
        );
    }

    /// In a namespace that declares its own `Result`, `Result.Ok` names that
    /// enum's variant, which is checked like any other.
    #[test]
    fn test_match_on_a_namespace_own_result_enum_is_checked() {
        let errors = literal_union_match_errors(
            r#"
        ::ep::own ns
        Result enum { Ok, Err, Pending }
        settle fn match (r: Result): Int {
            Result.Ok => { 1 }
            Result.Err => { 0 }
        }
        get-r fn (): Result { Result.Pending }
        settle-call fn (): Int {
            match get-r() {
                Result.Ok => { 1 }
                Result.Err => { 0 }
            }
        }
        "#,
        );
        assert_eq!(
            errors,
            vec![
                ("Result".to_string(), vec!["Pending".to_string()]),
                ("Result".to_string(), vec!["Pending".to_string()]),
            ],
        );
    }

    /// Another namespace's own `Result`, named in full or through an alias,
    /// is checked like any enum; `::hot::type/Result` is still the core one.
    #[test]
    fn test_match_on_another_namespace_result_enum_is_checked() {
        let errors = literal_union_match_errors(
            r#"
        ::ep::own ns
        Result enum { Ok, Err, Pending }
        get-r fn (): Result { Result.Pending }

        ::ep::use ns
        ::o ::ep::own
        S type "a" | "b"
        get-s fn (x: Str): S { "a" }
        in-full fn (): Int {
            match ::ep::own/get-r() {
                ::ep::own/Result.Ok => { 1 }
                ::ep::own/Result.Err => { 0 }
            }
        }
        by-alias fn (): Int {
            match ::o/get-r() {
                ::o/Result.Ok => { 1 }
            }
        }
        core fn (x: Str): Int {
            match get-s(x) {
                ::hot::type/Result.Ok => { 1 }
            }
        }
        "#,
        );
        assert_eq!(
            errors,
            vec![
                ("Result".to_string(), vec!["Pending".to_string()]),
                (
                    "Result".to_string(),
                    vec!["Err".to_string(), "Pending".to_string()]
                ),
            ],
        );
    }

    #[test]
    fn test_match_on_call_is_checked_against_declared_return_type() {
        let errors = literal_union_match_errors(
            r#"
        ::exh ns
        S type "a" | "b" | "c"
        get-s fn (x: Str): S { "a" }

        by-call fn (x: Str): Str {
            match get-s(x) {
                "a" => { "A" }
                "b" => { "B" }
            }
        }

        by-binding fn (x: Str): Str {
            s: S get-s(x)
            match s {
                "a" => { "A" }
                "b" => { "B" }
            }
        }

        by-param fn match (s: S): Str {
            "a" => { "A" }
            "b" => { "B" }
        }
        "#,
        );
        let missing_c = ("S".to_string(), vec![r#""c""#.to_string()]);
        assert_eq!(errors, vec![missing_c; 3]);
    }

    #[test]
    fn test_match_on_call_from_another_namespace_is_checked() {
        let errors = literal_union_match_errors(
            r#"
        ::exh::other ns
        T type "x" | "y"
        other-t fn (x: Str): T { "x" }

        ::exh ns
        ::o ::exh::other
        imported-t ::exh::other/other-t

        by-alias fn (x: Str): Str {
            match ::o/other-t(x) {
                "x" => { "X" }
            }
        }

        by-full-path fn (x: Str): Str {
            match ::exh::other/other-t(x) {
                "x" => { "X" }
            }
        }

        by-var-import fn (x: Str): Str {
            match imported-t(x) {
                "x" => { "X" }
            }
        }

        by-pipe fn (x: Str): Str {
            match x |> ::o/other-t() {
                "x" => { "X" }
            }
        }
        "#,
        );
        let missing_y = ("T".to_string(), vec![r#""y""#.to_string()]);
        assert_eq!(errors, vec![missing_y; 4]);
    }

    #[test]
    fn test_match_on_call_returning_closed_enum_is_checked() {
        let errors = literal_union_match_errors(
            r#"
        Dir enum { Up, Down, Left }
        get-dir fn (x: Str): Dir { Dir.Up }

        describe fn (x: Str): Str {
            match get-dir(x) {
                Dir.Up => { "up" }
            }
        }
        "#,
        );
        assert_eq!(
            errors,
            vec![(
                "Dir".to_string(),
                vec!["Down".to_string(), "Left".to_string()]
            )],
        );
    }

    #[test]
    fn test_match_on_call_uses_the_called_arity() {
        let errors = literal_union_match_errors(
            r#"
        S type "a" | "b"
        pick fn (x: Str): S { "a" }
        pick fn (x: Str, y: Str): Str { y }

        one fn (x: Str): Str {
            match pick(x) {
                "a" => { "A" }
            }
        }

        two fn (x: Str): Str {
            match pick(x, x) {
                "z" => { "Z" }
            }
        }
        "#,
        );
        assert_eq!(errors, vec![("S".to_string(), vec![r#""b""#.to_string()])]);
    }

    // A match on a path read off a call matches the value at that path, so
    // it is checked against that field's type, never the call's.
    #[test]
    fn test_match_on_a_field_of_a_call_uses_the_field_type() {
        let errors = literal_union_match_errors(
            r#"
        Letter type "a" | "b"
        Holder type { s: Letter }
        Circle type { radius: Int }
        Shape enum { Circle(Circle), Point }
        get-holder fn (x: Str): Holder { Holder({s: "a"}) }
        get-shape fn (x: Str): Shape { Shape.Point }

        by-field fn (x: Str): Str {
            match get-holder(x).s {
                "a" => { "A" }
            }
        }

        by-payload-field fn (x: Str): Str {
            match get-shape(x).radius {
                1 => { "one" }
            }
        }
        "#,
        );
        assert_eq!(
            errors,
            vec![("Letter".to_string(), vec![r#""b""#.to_string()])]
        );
    }

    #[test]
    fn test_match_on_call_without_closed_return_type_is_not_checked() {
        let errors = literal_union_match_errors(
            r#"
        Open type open "p" | "q"
        open-s fn (x: Str): Open { "p" }
        untyped fn (x: Str) { "p" }
        any-s fn (x: Str): Any { "p" }

        by-open fn (x: Str): Str {
            match open-s(x) {
                "p" => { "P" }
                _ => { "other" }
            }
        }

        by-untyped fn (x: Str): Str {
            match untyped(x) {
                "p" => { "P" }
            }
        }

        by-any fn (x: Str): Str {
            match any-s(x) {
                "p" => { "P" }
            }
        }

        by-unknown fn (x: Str): Str {
            match ::nowhere/missing(x) {
                "p" => { "P" }
            }
        }

        by-local-fn fn (get-s: Fn, x: Str): Str {
            match get-s(x) {
                "p" => { "P" }
            }
        }
        "#,
        );
        assert!(errors.is_empty(), "{:?}", errors);
    }

    #[test]
    fn test_covered_match_on_call_is_ok() {
        for arms in [
            r#""a" => { 1 }  "b" => { 2 }  "c" => { 3 }"#,
            r#""a" => { 1 }  _ => { 0 }"#,
            r#""a" => { 1 }  Any => { 0 }"#,
            r#""a" => { 1 }  "b" | "c" => { 2 }"#,
            r#"Str => { 1 }"#,
            // Arms naming `Result` match the call's Result, not its value.
            r#"Result.Ok => { 1 }  Result.Err => { 0 }"#,
        ] {
            let source = format!(
                "S type \"a\" | \"b\" | \"c\"\n\
                 get-s fn (x: Str): S {{ \"a\" }}\n\
                 rate fn (x: Str): Int {{\nmatch get-s(x) {{\n{}\n}}\n}}\n",
                arms.replace("  ", "\n")
            );
            let errors = literal_union_match_errors(&source);
            assert!(errors.is_empty(), "arms {:?} gave {:?}", arms, errors);
        }
    }

    #[test]
    fn test_inline_literal_union_match_is_checked() {
        let errors = literal_union_match_errors(
            r#"
        rate fn match (s: "low" | "high"): Int {
            "low" => { 1 }
        }
        "#,
        );
        assert_eq!(
            errors,
            vec![(
                r#""low" | "high""#.to_string(),
                vec![r#""high""#.to_string()]
            )],
        );
    }

    #[test]
    fn test_enum_match_ignores_literal_union_of_same_name_elsewhere() {
        let errors = literal_union_match_errors(
            r#"
        ::app::unions ns
        Status type "pending" | "active"

        ::app::enums ns
        Status enum { Pending, Active }
        describe fn (st: Status): Str {
            match st {
                Status.Pending => { "pending" }
                Status.Active => { "active" }
            }
        }
        "#,
        );
        assert!(errors.is_empty(), "{:?}", errors);
    }

    #[test]
    fn test_open_literal_union_match_is_not_checked_as_closed() {
        let errors = literal_union_match_errors(
            r#"
        Fruit type open "apple" | "banana"
        Fruit type open | "cherry"
        pick fn match (f: Fruit): Int {
            "apple" => { 1 }
            _ => { 0 }
        }
        "#,
        );
        assert!(errors.is_empty(), "{:?}", errors);
    }

    #[test]
    fn test_open_enum_variant_arrow_enrolls_for_match() {
        use crate::lang::errors::CompilerError;
        use crate::lang::parser::parse_hot;

        // An arrow `Triangle -> Shape.Tri` should enroll `Tri` in the
        // open enum's variant set. The match below covers only `Tri`,
        // but because the enum is open the type checker still requires
        // a `_` arm. Without one we expect OpenEnumMatchMissingDefault.
        let source = r#"
        Triangle type { base: Dec, height: Dec }
        Shape enum open { }
        Triangle -> Shape.Tri
        describe fn match (s: Shape): Str {
            Shape.Tri => { "triangle" }
        }
        "#;
        let program = parse_hot(source).expect("parse");
        let mut checker = TypeChecker::new();
        let _ = checker.check_program(&program);
        let has_open_err = checker.errors.errors.iter().any(|e| {
            matches!(
                e,
                CompilerError::OpenEnumMatchMissingDefault { enum_name, .. }
                    if enum_name == "Shape"
            )
        });
        assert!(
            has_open_err,
            "expected OpenEnumMatchMissingDefault for open enum extended via ->, got: {:?}",
            checker.errors.errors
        );
    }

    #[test]
    fn test_distinct_arrow_targets_do_not_conflict() {
        use crate::lang::parser::parse_hot;

        // Different variant targets on the same source type must NOT be
        // flagged as duplicates - `Shape.Tri` and `Drawable.Tri` are
        // distinct keys in the implementation registry.
        let source = r#"
        Triangle type { base: Dec, height: Dec }
        Shape enum open { }
        Drawable enum open { }
        Triangle -> Shape.Tri
        Triangle -> Drawable.Tri
        "#;
        let program = parse_hot(source).expect("parse");
        let mut checker = TypeChecker::new();
        // Other diagnostics may surface (e.g. for unrelated checks), but the
        // ambiguous-implementation error specifically must not.
        let _ = checker.check_program(&program);
        let bad = checker.errors.errors.iter().any(|e| {
            matches!(
                e,
                crate::lang::errors::CompilerError::AmbiguousTypeImplementation { .. }
            )
        });
        assert!(
            !bad,
            "distinct arrow targets must not produce an ambiguous-implementation error: {:?}",
            checker.errors.errors
        );
    }

    #[test]
    fn test_is_primitive_type_expr_distinguishes_named_shadow() {
        // Built-in primitive variants are primitive.
        assert!(TypeChecker::is_primitive_type_expr(&TypeExpr::Str));
        assert!(TypeChecker::is_primitive_type_expr(&TypeExpr::Int));
        assert!(TypeChecker::is_primitive_type_expr(&TypeExpr::Dec));
        assert!(TypeChecker::is_primitive_type_expr(&TypeExpr::Bool));
        assert!(TypeChecker::is_primitive_type_expr(&TypeExpr::Bytes));
        assert!(TypeChecker::is_primitive_type_expr(&TypeExpr::Null));
        assert!(TypeChecker::is_primitive_type_expr(&TypeExpr::Any));

        // `Optional<primitive>` is also primitive.
        assert!(TypeChecker::is_primitive_type_expr(&TypeExpr::Optional(
            Arc::new(TypeExpr::Str)
        )));

        // A user-declared type that shadows a primitive's short name is NOT
        // primitive — this is the whole point of the helper.
        assert!(!TypeChecker::is_primitive_type_expr(&TypeExpr::Named(
            "::myapp/Str".to_string()
        )));
        // Even a bare unqualified `Named("Str")` is not primitive (the parser
        // produces `TypeExpr::Str` for the genuine primitive).
        assert!(!TypeChecker::is_primitive_type_expr(&TypeExpr::Named(
            "Str".to_string()
        )));
        // Plain user types are not primitive.
        assert!(!TypeChecker::is_primitive_type_expr(&TypeExpr::Named(
            "User".to_string()
        )));

        // The legacy name-based check, by contrast, would happily accept the
        // shadowed name — confirming the helpers really do diverge.
        assert!(TypeChecker::is_primitive_type_name("Str"));
    }

    #[test]
    fn test_literal_type_display() {
        assert_eq!(
            format!("{}", LiteralType::Str("apple".to_string())),
            "\"apple\""
        );
        assert_eq!(format!("{}", LiteralType::Int(42)), "42");
        assert_eq!(format!("{}", LiteralType::Dec("3.14".to_string())), "3.14");
        assert_eq!(format!("{}", LiteralType::Bool(true)), "true");
        assert_eq!(format!("{}", LiteralType::Bool(false)), "false");
        assert_eq!(format!("{}", LiteralType::Null), "null");
    }

    #[test]
    fn test_open_literal_union_accumulates_members() {
        use crate::lang::parser::parse_hot;

        // Two top-level declarations of `Fruit` in the same namespace
        // — the second extends the first. The accumulated member set
        // should contain all four members.
        let source = r#"
        ::test::lit ns
        Fruit type open "apple" | "banana"
        Fruit type open | "kiwi"
        Fruit type open "mango" | "pineapple"
        "#;
        let program = parse_hot(source).expect("parse");
        let mut checker = TypeChecker::new();
        let _ = checker.check_program(&program);

        assert!(
            checker.errors.errors.is_empty(),
            "open-union accumulation should not produce errors: {:?}",
            checker.errors.errors
        );

        let entry = checker
            .context
            .types
            .get("Fruit")
            .expect("Fruit type entry");
        assert!(entry.is_literal_union, "Fruit must be a literal union");
        assert!(entry.is_open, "Fruit must be open");
        let members: Vec<&str> = entry
            .literal_members
            .iter()
            .map(|lit| match lit {
                LiteralType::Str(s) => s.as_str(),
                _ => "",
            })
            .collect();
        assert_eq!(
            members,
            vec!["apple", "banana", "kiwi", "mango", "pineapple"],
            "members should accumulate in declaration order"
        );
    }

    #[test]
    fn test_open_literal_union_dedupes_members() {
        use crate::lang::parser::parse_hot;

        let source = r#"
        ::test::lit ns
        Fruit type open "apple" | "banana"
        Fruit type open | "apple"
        "#;
        let program = parse_hot(source).expect("parse");
        let mut checker = TypeChecker::new();
        let _ = checker.check_program(&program);

        assert!(
            checker.errors.errors.is_empty(),
            "duplicate member should be silently deduped, not error: {:?}",
            checker.errors.errors
        );
        let entry = checker.context.types.get("Fruit").expect("Fruit");
        assert_eq!(
            entry.literal_members.len(),
            2,
            "duplicate member must not be added twice"
        );
    }

    #[test]
    fn test_closed_then_open_literal_union_is_error() {
        use crate::lang::errors::CompilerError;
        use crate::lang::parser::parse_hot;

        let source = r#"
        ::test::lit ns
        Fruit type "apple" | "banana"
        Fruit type open | "kiwi"
        "#;
        let program = parse_hot(source).expect("parse");
        let mut checker = TypeChecker::new();
        let _ = checker.check_program(&program);
        let has_mismatch = checker.errors.errors.iter().any(|e| {
            matches!(
                e,
                CompilerError::OpenLiteralUnionMismatch { type_name, .. }
                    if type_name == "Fruit"
            )
        });
        assert!(
            has_mismatch,
            "extending a closed union with an open declaration must emit OpenLiteralUnionMismatch: {:?}",
            checker.errors.errors
        );
    }

    #[test]
    fn test_open_then_closed_literal_union_is_error() {
        use crate::lang::errors::CompilerError;
        use crate::lang::parser::parse_hot;

        let source = r#"
        ::test::lit ns
        Fruit type open "apple" | "banana"
        Fruit type "kiwi"
        "#;
        let program = parse_hot(source).expect("parse");
        let mut checker = TypeChecker::new();
        let _ = checker.check_program(&program);
        let has_mismatch = checker.errors.errors.iter().any(|e| {
            matches!(
                e,
                CompilerError::OpenLiteralUnionMismatch { type_name, .. }
                    if type_name == "Fruit"
            )
        });
        assert!(
            has_mismatch,
            "re-declaring an open union as closed must emit OpenLiteralUnionMismatch: {:?}",
            checker.errors.errors
        );
    }

    #[test]
    fn test_cross_namespace_same_short_name_is_independent() {
        use crate::lang::errors::CompilerError;
        use crate::lang::parser::parse_hot;

        // Two `Fruit` types in different namespaces — one closed, one
        // open. They are unrelated; the closed↔open mismatch check must
        // NOT fire across namespace boundaries.
        let source = r#"
        ::test::a ns
        Fruit type "apple" | "banana"

        ::test::b ns
        Fruit type open | "kiwi"
        "#;
        let program = parse_hot(source).expect("parse");
        let mut checker = TypeChecker::new();
        let _ = checker.check_program(&program);
        let has_mismatch = checker
            .errors
            .errors
            .iter()
            .any(|e| matches!(e, CompilerError::OpenLiteralUnionMismatch { .. }));
        assert!(
            !has_mismatch,
            "different namespaces sharing a short name must not trigger the mismatch check: {:?}",
            checker.errors.errors
        );
    }

    #[test]
    fn test_open_modifier_on_non_literal_alias_is_error() {
        // The type-checker guard on its own, from a hand-built AST. The
        // test below covers the same source through the parser.
        use crate::lang::ast::{Sym, TypeDef, TypeExpr as AstTy};
        use crate::lang::errors::CompilerError;

        let bad = TypeDef {
            name: Sym::String("Foo".to_string()),
            fields: None,
            // `open` modifier with a non-literal alias (using a literal
            // we then wrap in something else would work — here we use a
            // single bool literal mixed with a non-literal stand-in).
            // To keep the assert focused, supply a `Named` alias which
            // is unambiguously not a literal union.
            type_alias: Some(AstTy::Named("Int".to_string())),
            variants: None,
            constructor_functions: None,
            implementations: None,
            is_open: true,
            refinement: None,
        };

        let mut checker = TypeChecker::new();
        checker.register_enum_metadata("Foo", "::test::lit", &bad, None);
        let has_misuse = checker.errors.errors.iter().any(|e| {
            matches!(
                e,
                CompilerError::OpenLiteralUnionMismatch { type_name, message, .. }
                    if type_name == "Foo" && message.contains("only applies to literal unions")
            )
        });
        assert!(
            has_misuse,
            "open modifier on non-literal alias must emit OpenLiteralUnionMismatch: {:?}",
            checker.errors.errors
        );

        // Sanity: also verify the entry was NOT marked as a literal union.
        let entry = checker.context.types.get("Foo").expect("Foo entry");
        assert!(
            !entry.is_literal_union,
            "non-literal alias must not be marked as literal-union despite `open`"
        );
        assert!(entry.literal_members.is_empty());
    }

    #[test]
    fn test_open_before_a_type_name_is_the_modifier_not_a_type() {
        use crate::lang::errors::CompilerError;
        use crate::lang::parser::parse_hot;

        for alias in ["Int", "::hot::type/Int", "Vec<Str>"] {
            let source = format!("::test::lit ns\nCount type open {alias}\n");
            let program = parse_hot(&source).expect("parse");
            let mut checker = TypeChecker::new();
            let _ = checker.check_program(&program);
            assert!(
                checker.errors.errors.iter().any(|e| matches!(
                    e,
                    CompilerError::OpenLiteralUnionMismatch { type_name, .. } if type_name == "Count"
                )),
                "`Count type open {alias}` must be rejected: {:?}",
                checker.errors.errors
            );
        }

        // A lowercase name after `open` is not a type, so `open` keeps its
        // old reading there and the parser does not take it as the modifier.
        let program = parse_hot("::test::lit ns\nCount type open\n").expect("parse");
        let mut checker = TypeChecker::new();
        let _ = checker.check_program(&program);
        assert!(
            !checker
                .errors
                .errors
                .iter()
                .any(|e| matches!(e, CompilerError::OpenLiteralUnionMismatch { .. }))
        );
    }

    #[test]
    fn test_extract_literal_members_pure_union() {
        use crate::lang::ast::{LiteralType as AstLit, TypeExpr as AstTy};

        let alias = AstTy::Union(vec![
            AstTy::Literal(AstLit::Str("a".to_string())),
            AstTy::Literal(AstLit::Str("b".to_string())),
        ]);
        let members = TypeChecker::extract_literal_members(&alias);
        assert_eq!(members.len(), 2);
        assert!(matches!(&members[0], LiteralType::Str(s) if s == "a"));
        assert!(matches!(&members[1], LiteralType::Str(s) if s == "b"));
    }

    #[test]
    fn test_extract_literal_members_single_literal() {
        use crate::lang::ast::{LiteralType as AstLit, TypeExpr as AstTy};

        let alias = AstTy::Literal(AstLit::Int(42));
        let members = TypeChecker::extract_literal_members(&alias);
        assert_eq!(members.len(), 1);
        assert!(matches!(&members[0], LiteralType::Int(42)));
    }

    #[test]
    fn test_extract_literal_members_mixed_returns_empty() {
        use crate::lang::ast::{LiteralType as AstLit, TypeExpr as AstTy};

        // `"a" | Int` is not a pure literal union — must return empty
        // so the caller treats the alias as a non-literal type.
        let alias = AstTy::Union(vec![
            AstTy::Literal(AstLit::Str("a".to_string())),
            AstTy::Named("Int".to_string()),
        ]);
        let members = TypeChecker::extract_literal_members(&alias);
        assert!(
            members.is_empty(),
            "mixed alias must not be treated as literal union"
        );
    }

    #[test]
    fn test_open_literal_union_compatibility_matches_closed() {
        // Sanity check: the accumulated open-union TypeExpr produces the
        // same `types_are_compatible` answers as the equivalent closed
        // union. Open literal unions should not introduce any new
        // leniency or strictness in subtype checks — they share the
        // same shape (`Union<Literal<...>>`) and the same compatibility
        // code path.
        use crate::lang::parser::parse_hot;

        let open_src = r#"
        ::test::lit ns
        Fruit type open "apple" | "banana"
        Fruit type open | "kiwi"
        "#;
        let closed_src = r#"
        ::test::lit ns
        Fruit type "apple" | "banana" | "kiwi"
        "#;

        let mut open_checker = TypeChecker::new();
        let _ = open_checker.check_program(&parse_hot(open_src).expect("parse open"));
        let mut closed_checker = TypeChecker::new();
        let _ = closed_checker.check_program(&parse_hot(closed_src).expect("parse closed"));

        let open_ty = open_checker
            .qualified_types
            .get("::test::lit/Fruit")
            .cloned()
            .or_else(|| open_checker.qualified_types.get("Fruit").cloned())
            .expect("open Fruit must be registered");
        let closed_ty = closed_checker
            .qualified_types
            .get("::test::lit/Fruit")
            .cloned()
            .or_else(|| closed_checker.qualified_types.get("Fruit").cloned())
            .expect("closed Fruit must be registered");

        // Probe a mix of in-set and out-of-set literals; the answers
        // should be identical for both checkers.
        let probes = [
            TypeExpr::Literal(LiteralType::Str("apple".to_string())),
            TypeExpr::Literal(LiteralType::Str("kiwi".to_string())),
            TypeExpr::Literal(LiteralType::Str("grape".to_string())),
            TypeExpr::Str,
            TypeExpr::Int,
        ];
        for probe in probes.iter() {
            assert_eq!(
                open_checker.types_are_compatible(&open_ty, probe),
                closed_checker.types_are_compatible(&closed_ty, probe),
                "open and closed literal unions must agree on compatibility for {:?}",
                probe
            );
        }
    }

    #[test]
    fn test_open_literal_union_nested_extension_is_error() {
        // Open literal-union extensions must live at top level. A
        // `Foo type open | "x"` declaration found inside a function
        // body must trigger OpenLiteralUnionMismatch so the
        // accumulated member set stays trivially auditable from the
        // top-level scope alone.
        use crate::lang::errors::CompilerError;
        use crate::lang::parser::parse_hot;

        let source = r#"
        ::test::lit ns
        Fruit type open "apple" | "banana"
        nested fn () {
          Fruit type open | "kiwi"
          "apple"
        }
        "#;
        let program = parse_hot(source).expect("parse");
        let mut checker = TypeChecker::new();
        let _ = checker.check_program(&program);
        let has_nested = checker.errors.errors.iter().any(|e| {
            matches!(
                e,
                CompilerError::OpenLiteralUnionMismatch { type_name, message, .. }
                    if type_name == "Fruit" && message.contains("top level")
            )
        });
        assert!(
            has_nested,
            "nested open literal-union extension must emit OpenLiteralUnionMismatch: {:?}",
            checker.errors.errors
        );
    }

    #[test]
    fn test_inline_literal_unions_in_annotations() {
        use crate::lang::parser::parse_hot;

        let source = r#"
        ::test::inline ns
        pick fn (mode: "fast" | "slow", size: "s" | "m" | null, tags: Vec<"x" | "y">): "ok" | "no" { "ok" }
        picked pick("fast", null, ["x"])
        speed: "fast" | "slow" "fast"
        lam (m: 1 | 2 | 3) { m }
        lam-result lam(2)
        maybe fn (s: Str | null): Str { "ok" }
        maybe-result maybe(null)
        "#;
        let mut checker = TypeChecker::new();
        let _ = checker.check_program(&parse_hot(source).expect("parse"));
        assert!(
            checker.errors.errors.is_empty(),
            "inline literal annotations should resolve: {:?}",
            checker.errors.errors
        );

        // The literals are real types, not `Any`: a wrong base type is rejected.
        let source = r#"
        ::test::inline ns
        pick fn (mode: "fast" | "slow"): Str { mode }
        picked pick(1)
        "#;
        let mut checker = TypeChecker::new();
        let _ = checker.check_program(&parse_hot(source).expect("parse"));
        assert!(
            !checker.errors.errors.is_empty()
                && !checker
                    .errors
                    .errors
                    .iter()
                    .any(|e| matches!(e, CompilerError::UnresolvedType { .. })),
            "an Int argument should mismatch a string literal union: {:?}",
            checker.errors.errors
        );
    }

    #[test]
    fn test_type_annotation_splits_at_top_level() {
        let mut checker = TypeChecker::new();
        let lit = |s: &str| TypeExpr::Literal(LiteralType::Str(s.to_string()));
        let cases = [
            (
                r#""a | b" | "c""#,
                TypeExpr::union_from(vec![lit("a | b"), lit("c")]),
            ),
            (
                "Vec<Int | Str>",
                TypeExpr::Vec(Arc::new(TypeExpr::union_from(vec![
                    TypeExpr::Int,
                    TypeExpr::Str,
                ]))),
            ),
            (
                "Map<Str, Int | Dec>",
                TypeExpr::Map(
                    Arc::new(TypeExpr::Str),
                    Arc::new(TypeExpr::union_from(vec![TypeExpr::Int, TypeExpr::Dec])),
                ),
            ),
            (
                r#"Map<Str, "x,y">"#,
                TypeExpr::Map(Arc::new(TypeExpr::Str), Arc::new(lit("x,y"))),
            ),
            (
                "Str | null",
                TypeExpr::union_from(vec![TypeExpr::Str, TypeExpr::Literal(LiteralType::Null)]),
            ),
        ];
        for (annotation, expected) in cases {
            assert_eq!(
                checker.parse_type_annotation(annotation, None),
                expected,
                "{annotation}"
            );
        }
        assert!(
            checker.errors.errors.is_empty(),
            "{:?}",
            checker.errors.errors
        );
    }

    #[test]
    fn test_null_literal_accepts_null() {
        let checker = TypeChecker::new();
        let null_lit = TypeExpr::Literal(LiteralType::Null);
        assert!(checker.types_are_compatible(&null_lit, &TypeExpr::Null));
        assert!(checker.types_are_compatible(
            &TypeExpr::union_from(vec![TypeExpr::Str, null_lit]),
            &TypeExpr::Null
        ));
    }

    #[test]
    fn test_nested_arrow_inside_function_is_error() {
        // Type-implementation arrows mutate the global impl_registry, so
        // declaring one inside a function body is a hidden global side
        // effect. Mirror the top-level-only rule used for open literal-
        // union extensions and reject the construct with
        // `NestedTypeImplementation` so users see one clear diagnostic
        // instead of confusing cross-test impl pollution at runtime.
        use crate::lang::errors::CompilerError;
        use crate::lang::parser::parse_hot;

        let source = r#"
        ::test::nested-arrow ns
        Date type { year: Int, month: Int, day: Int }
        offender fn () {
          Date -> Str fn (d: Date): Str {
            `${d.year}-${d.month}-${d.day}`
          }
          Str(Date({year: 2025, month: 1, day: 1}))
        }
        "#;
        let program = parse_hot(source).expect("parse");
        let mut checker = TypeChecker::new();
        let _ = checker.check_program(&program);
        let has_nested = checker.errors.errors.iter().any(|e| {
            matches!(
                e,
                CompilerError::NestedTypeImplementation { source_type, target_type, .. }
                    if source_type == "Date" && target_type == "Str"
            )
        });
        assert!(
            has_nested,
            "nested `Date -> Str` arrow must emit NestedTypeImplementation: {:?}",
            checker.errors.errors
        );
    }

    #[test]
    fn test_nested_arrow_attached_to_inline_typedef_is_error() {
        // Even when the arrow is part of a `type { ... } impl { ... }` block
        // declared inside a function, it still leaks globally. Reject it.
        use crate::lang::errors::CompilerError;
        use crate::lang::parser::parse_hot;

        let source = r#"
        ::test::nested-arrow-inline ns
        offender fn () {
          Score type {
            value: Int
          }

          Score -> Int fn (s: Score): Int {
            s.value
          }

          Int(Score({value: 42}))
        }
        "#;
        let program = parse_hot(source).expect("parse");
        let mut checker = TypeChecker::new();
        let _ = checker.check_program(&program);
        let has_nested = checker.errors.errors.iter().any(|e| {
            matches!(
                e,
                CompilerError::NestedTypeImplementation { source_type, target_type, .. }
                    if source_type == "Score" && target_type == "Int"
            )
        });
        assert!(
            has_nested,
            "nested `Score -> Int` arrow must emit NestedTypeImplementation: {:?}",
            checker.errors.errors
        );
    }

    #[test]
    fn test_top_level_arrow_is_allowed() {
        // The mirror of the above: top-level arrows must continue to work
        // without complaint. Sanity-check that we did not over-reject.
        use crate::lang::errors::CompilerError;
        use crate::lang::parser::parse_hot;

        let source = r#"
        ::test::top-arrow ns
        Date type { year: Int, month: Int, day: Int }
        Date -> Str fn (d: Date): Str {
          `${d.year}-${d.month}-${d.day}`
        }
        "#;
        let program = parse_hot(source).expect("parse");
        let mut checker = TypeChecker::new();
        let _ = checker.check_program(&program);
        let has_nested = checker
            .errors
            .errors
            .iter()
            .any(|e| matches!(e, CompilerError::NestedTypeImplementation { .. }));
        assert!(
            !has_nested,
            "top-level arrows must not be flagged as nested: {:?}",
            checker.errors.errors
        );
    }

    /// A chain longer than any fixed round budget must still resolve. The
    /// worklist shrinks every productive round, so termination comes from
    /// running out of deferred entries rather than from a cap that would
    /// silently leave deep chains typed `Any`.
    #[test]
    fn long_reverse_ordered_alias_chains_fully_resolve() {
        use crate::lang::parser::parse_hot;
        const DEPTH: usize = 12;

        // Declared in dependency-reverse order: n depends on n-1, ... , 0 is
        // the only concrete type. Worst case for a naive fixed point.
        let mut source = String::from("\n");
        for level in (1..=DEPTH).rev() {
            source.push_str(&format!(
                "        ::deep::n{} ns\n        v ::deep::n{}/v\n\n",
                level,
                level - 1
            ));
        }
        source.push_str("        ::deep::n0 ns\n        v: Str \"hi\"\n");

        let program = parse_hot(&source).expect("parse");
        let mut checker = TypeChecker::new();
        let _ = checker.check_program(&program);

        let deepest = format!("::deep::n{}/v", DEPTH);
        let resolved = checker
            .qualified_variables
            .get(&deepest)
            .cloned()
            .unwrap_or(TypeExpr::Any);
        assert!(
            matches!(resolved, TypeExpr::Str),
            "{} must resolve through the full chain to Str, got {:?}",
            deepest,
            resolved
        );
    }

    /// Alias chains must resolve regardless of namespace iteration order.
    ///
    /// The qualified-variable fixed point terminated when the map stopped
    /// *growing*, but a pass can refine a type (`Any` -> `Str`) without adding
    /// a key. With namespaces visited in dependency-reverse order, that let
    /// the loop stop one pass early and leave the deepest alias unresolved.
    #[test]
    fn deep_alias_chains_resolve_in_dependency_reverse_order() {
        use crate::lang::parser::parse_hot;
        let source = r#"
        ::chain::c ns
        z ::chain::b/y

        ::chain::b ns
        y ::chain::a/x

        ::chain::a ns
        x: Str "hi"
        "#;
        let program = parse_hot(source).expect("parse");
        let mut checker = TypeChecker::new();
        let _ = checker.check_program(&program);

        let resolved = checker
            .qualified_variables
            .get("::chain::c/z")
            .cloned()
            .unwrap_or(TypeExpr::Any);
        assert!(
            matches!(resolved, TypeExpr::Str),
            "::chain::c/z must resolve through b -> a to Str, got {:?}",
            resolved
        );
    }

    /// Check `source` with each function and type a body declares given
    /// its own name, as the compiler checks it.
    fn check_renamed(source: &str) -> TypeChecker {
        let mut program = crate::lang::parser::parse_hot(source).expect("parse");
        local_names::rename(&mut program, &|_| false);
        let mut checker = TypeChecker::new();
        let _ = checker.check_program(&program);
        checker
    }

    /// An enum a body declares is registered under its qualified name, so
    /// a `match` naming each of its variants is exhaustive.
    #[test]
    fn match_on_a_local_enum_is_exhaustive() {
        let checker = check_renamed(
            r#"
        ::test ns
        f fn (): Int {
          Dir enum { Up, Down }
          Msg enum { Count(Int), Empty }
          go fn (d: Dir): Int { match d { Dir.Up => { 1 } Dir.Down => { 2 } } }
          g fn match (m: Msg): Int { Msg.Count => { 1 } Msg.Empty => { 0 } }
          add(go(Dir.Up), g(Msg.Empty))
        }
        "#,
        );
        assert!(
            checker.errors.errors.is_empty() && checker.errors.warnings.is_empty(),
            "{:?} {:?}",
            checker.errors.errors,
            checker.errors.warnings
        );
        assert_eq!(
            checker.qualified_types.get("::test/Dir@f"),
            Some(&TypeExpr::Named("::test/Dir@f".to_string()))
        );
    }

    /// A variant a `match` on a local enum leaves out is reported.
    #[test]
    fn match_on_a_local_enum_reports_a_missing_variant() {
        let checker = check_renamed(
            r#"
        ::test ns
        f fn (): Int {
          Dir enum { Up, Down }
          go fn (d: Dir): Int { match d { Dir.Up => { 1 } } }
          go(Dir.Up)
        }
        "#,
        );
        let missing: Vec<&Vec<String>> = checker
            .errors
            .errors
            .iter()
            .filter_map(|e| match e {
                CompilerError::NonExhaustiveMatch {
                    missing_variants, ..
                } => Some(missing_variants),
                _ => None,
            })
            .collect();
        assert_eq!(missing, vec![&vec!["Down".to_string()]]);
    }

    /// An alias a body declares resolves to its base, as a top-level one
    /// does.
    #[test]
    fn local_alias_resolves_to_its_base() {
        let checker = check_renamed(
            r#"
        ::test ns
        f fn (): Any {
          Meters type Int
          ws: Vec<Meters> [1, 2]
          ws
        }
        "#,
        );
        assert_eq!(
            checker.qualified_types.get("::test/Meters@f"),
            Some(&TypeExpr::Int)
        );
        assert!(
            checker.errors.errors.is_empty() && checker.errors.warnings.is_empty(),
            "{:?} {:?}",
            checker.errors.errors,
            checker.errors.warnings
        );
    }

    /// The fallback locations look for a body's type by its written name.
    #[test]
    fn fallback_locations_find_a_local_type_as_written() {
        let source = "::test ns\nf fn () {\n  Pt type { n: Int }\n  Pt({n: 1})\n}\n";
        let mut checker = TypeChecker::new();
        checker.set_source_info(Some(PathBuf::from("t.hot")), Some(source.to_string()));
        let by_type = checker
            .create_error_location_for_type("Pt@f")
            .expect("location");
        assert_eq!((by_type.line, by_type.column, by_type.length), (3, 3, 2));
        let by_call = checker
            .create_error_location_for_function_call("Pt@f")
            .expect("location");
        assert_eq!((by_call.line, by_call.column, by_call.length), (3, 3, 2));
        checker.current_def_src = Some(Source {
            file: Some("t.hot".to_string()),
            line: 2,
            column: 1,
            position: 10,
            length: 1,
        });
        let in_definition = checker.definition_location_of("Pt@f").expect("location");
        assert_eq!(
            (
                in_definition.line,
                in_definition.column,
                in_definition.length
            ),
            (3, 3, 2)
        );
    }
}
