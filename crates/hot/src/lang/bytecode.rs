// Bytecode instruction set for Hot.
//
// This module defines a register-based bytecode instruction set optimized for Hot's
// language features including flows, lazy evaluation, and type dispatch.

use ahash::{AHashMap, AHashSet};
use indexmap::IndexMap;
use std::fmt;
use std::sync::Arc;

/// Register identifier - uses u32 for large programs with many packages
pub type RegisterId = u32;

/// Constant pool index - references to literal values stored separately
pub type ConstantId = u32;

/// Function identifier - interned function references for fast dispatch
pub type FunctionId = u32;

/// Type identifier - interned type references for fast type checking
pub type TypeId = u16;

/// Jump offset for control flow instructions
pub type JumpOffset = i32;

/// Flow types for Hot language flows
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub enum FlowType {
    Serial,
    Parallel,
    Pipe,
    Cond,
    CondAll,
    Match,
    MatchAll,
}

/// Flow result modifiers
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub enum FlowResultModifier {
    One, // Return single value (tail for serial, tail for cond)
    Map, // Return all results as map
    Vec, // Return all results as vector of values
}

/// Scope types for lexical scoping
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub enum ScopeType {
    /// Function scope (parameters and local variables)
    Function,
    /// Lambda scope (captures outer variables)
    Lambda,
    /// Flow scope (serial, parallel, pipe flows)
    Flow,
    /// Namespace scope (top-level variables)
    Namespace,
}

/// Bytecode instruction set optimized for Hot language features
#[derive(
    Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub enum Instruction {
    // === Value Operations ===
    /// Load constant from constant pool into register
    LoadConst {
        dest: RegisterId,
        constant: ConstantId,
    },

    /// Move value from one register to another
    Move { dest: RegisterId, src: RegisterId },

    /// Load function reference into register
    LoadFunctionRef {
        dest: RegisterId,
        function_name: ConstantId,
    },

    /// Load type reference into register (for variant union types)
    LoadTypeRef {
        dest: RegisterId,
        type_ref: ConstantId,
    },

    // === Flow Control Instructions ===
    /// Begin a flow execution context
    BeginFlow {
        flow_type: FlowType,
        result_modifier: FlowResultModifier,
        /// Boxed: SourceLocation is ~56 bytes and would otherwise set the
        /// size of every Instruction in every program.
        source: Option<Box<SourceLocation>>,
        /// StringRef constant with the user-facing callable this flow was
        /// inlined from (e.g. "::hot::bool/if" for compiler-inlined `if()`).
        /// The emitter uses it as the traced call name so searching for the
        /// original function still finds these calls; `None` for ordinary
        /// flows, which trace under a synthetic name like `<cond>`.
        #[serde(default)]
        origin_name: Option<ConstantId>,
    },

    /// End a flow execution context and collect results
    EndFlow { dest: RegisterId },

    /// Execute a branch in conditional flow
    CondBranch {
        condition: RegisterId,
        target: JumpOffset,
    },

    /// Start of a conditional branch - evaluate condition and skip if false
    CondBranchStart {
        branch_name: ConstantId,
        condition: RegisterId,
        skip_target: JumpOffset,
    },

    /// End of a conditional branch - collect result
    CondBranchEnd {
        branch_name: ConstantId,
        result: RegisterId,
    },

    /// Pipe value to next operation (for pipe flows)
    Pipe { dest: RegisterId, src: RegisterId },

    // === Function Definition Instructions ===
    /// Define a function and store it in a register
    DefineFunction {
        dest: RegisterId,
        function_id: FunctionId,
    },

    // === Arithmetic Operations ===
    /// Add two registers, store result in dest
    Add {
        dest: RegisterId,
        left: RegisterId,
        right: RegisterId,
    },

    /// Subtract right from left, store result in dest
    Sub {
        dest: RegisterId,
        left: RegisterId,
        right: RegisterId,
    },

    /// Multiply two registers, store result in dest
    Mul {
        dest: RegisterId,
        left: RegisterId,
        right: RegisterId,
    },

    // === Comparison Operations ===
    /// Compare equality, store boolean result in dest
    Eq {
        dest: RegisterId,
        left: RegisterId,
        right: RegisterId,
    },

    /// Check if a string ends with a suffix, store boolean result in dest
    StrEndsWith {
        dest: RegisterId,
        string: RegisterId,
        suffix: RegisterId,
    },

    /// Check if a string starts with a prefix, store boolean result in dest
    StrStartsWith {
        dest: RegisterId,
        string: RegisterId,
        prefix: RegisterId,
    },

    /// Compare greater than, store boolean result in dest
    Gt {
        dest: RegisterId,
        left: RegisterId,
        right: RegisterId,
    },

    /// Compare less than, store boolean result in dest
    Lt {
        dest: RegisterId,
        left: RegisterId,
        right: RegisterId,
    },

    // === Function Calls ===
    /// Call function with arguments from consecutive registers
    Call {
        dest: RegisterId,
        function: FunctionId,
        args_start: RegisterId,
        args_count: u8,
    },

    /// Call native library function (hotlib)
    CallNative {
        dest: RegisterId,
        function: FunctionId,
        args_start: RegisterId,
        args_count: u8,
    },

    /// Call lambda function with parameter binding
    CallLambda {
        dest: RegisterId,
        lambda: RegisterId,
        args_start: RegisterId,
        args_count: u8,
    },

    /// Call function with spread arguments
    /// At runtime, args marked in spread_mask are unpacked (they should be Vecs)
    CallWithSpread {
        dest: RegisterId,
        function: FunctionId,
        args_start: RegisterId,
        args_count: u8,
        spread_mask: u64, // Bitmask: bit i = 1 means arg i should be spread
    },

    /// Call user-defined function directly by function ID
    CallUserFunction {
        dest: RegisterId,
        function_id: FunctionId,
        args_start: RegisterId,
        args_count: u8,
    },

    /// Tail call optimization - reuse current stack frame for self-recursive calls.
    /// Instead of pushing a new stack frame, this instruction updates the current
    /// function's parameters with new argument values and jumps back to the start
    /// of the function. This prevents stack overflow for tail-recursive functions.
    TailCall {
        /// The function ID to tail-call (must be the same as the current function)
        function_id: FunctionId,
        /// Starting register for arguments
        args_start: RegisterId,
        /// Number of arguments
        args_count: u8,
    },

    /// Execute template literal with interpolation
    TemplateInterpolate {
        dest: RegisterId,
        parts_start: RegisterId,
        parts_count: u8,
    },

    /// Access property on object (dot access)
    DotAccess {
        dest: RegisterId,
        object: RegisterId,
        property: ConstantId,
    },

    /// Access property on object, or use default value if property doesn't exist
    DotAccessOrDefault {
        dest: RegisterId,
        object: RegisterId,
        property: ConstantId,
        default_value: ConstantId,
    },

    /// Access property on object with dynamic key from register
    /// Used for obj[var] where var is a runtime variable
    DynamicDotAccess {
        dest: RegisterId,
        object: RegisterId,
        property: RegisterId, // Register containing the key/index value
    },

    /// Set property on object with dynamic key from register
    /// Used for obj[var] = value where var is a runtime variable
    DynamicDotSet {
        object: RegisterId,
        property: RegisterId, // Register containing the key/index value
        value: RegisterId,
        /// Whether this writes a part of a deep path back (see `DotSet`).
        back: bool,
    },

    /// Set property on object (dot assignment)
    DotSet {
        object: RegisterId,
        property: ConstantId,
        value: RegisterId,
        /// Whether this writes a part of a deep path back into the value
        /// holding it (`m.i.n v` writes `m.i` back into `m`). A part whose
        /// update failed is its `ConstraintError`, which the holder then
        /// becomes in place of the write.
        back: bool,
    },

    /// Append value to vector (items[] = value syntax)
    VecAppend { vec: RegisterId, value: RegisterId },

    /// Get the type path of any value (including primitives)
    /// For Int -> "::hot::type/Int", for custom types -> their $type field, etc.
    GetTypePath { dest: RegisterId, value: RegisterId },

    /// Call Rust hotlib function explicitly (call-lib in Hot code)
    CallLibBuiltin {
        dest: RegisterId,
        function: RegisterId,
        args: RegisterId,
    },

    /// Call Hot user-defined function explicitly (call in Hot code)

    // === Control Flow ===
    /// Unconditional jump
    Jump { offset: JumpOffset },

    /// Jump if register contains truthy value
    JumpIf {
        condition: RegisterId,
        offset: JumpOffset,
    },

    /// Jump if register contains falsy value
    JumpIfNot {
        condition: RegisterId,
        offset: JumpOffset,
    },

    /// Return from function with value in register
    Return { value: RegisterId },

    // === Type Operations ===
    /// Extract inner value from a typed object for variant construction.
    /// If the input has a $val field (is a typed object), extract that $val.
    /// Otherwise, return the input as-is.
    /// This allows both `Variant({...})` and `Variant(Type({...}))` to work equivalently.
    ExtractInnerVal { dest: RegisterId, src: RegisterId },

    /// Construct a typed object with recursive nested type construction.
    /// type_info is a constant containing: {$type: "TypeName", $fields: {field_name: "TypeName", ...}}
    /// For each field with a custom type, recursively constructs that type.
    /// Result is {$type: "TypeName", $val: {field1: typed_val1, ...}}
    ConstructTyped {
        dest: RegisterId,
        src: RegisterId,
        type_info: ConstantId,
    },

    /// Check if a value is of a given type (by type path string).
    /// This is the unified type checking used by `match` and `is-type`.
    /// Handles:
    /// - Primitives (Int, Str, Bool, etc.)
    /// - Custom types (User, Order, etc.)
    /// - Enum variants (Result.Ok, Result.Err, Direction.Up, etc.)
    /// - Type-level matching (Result matches Result.Ok and Result.Err)
    ///
    /// Returns true if:
    /// - Exact match: value's type path equals the expected type path
    /// - Type-level match: value's type path starts with expected + "."
    IsType {
        dest: RegisterId,
        value: RegisterId,
        type_path: RegisterId, // Register containing the type path string
    },

    /// Ensure a value is wrapped in a Result type for match flow pattern matching.
    /// If the value is already a Result (Ok or Err), it is left unchanged.
    /// If the value is any other type, it is wrapped in Result.Ok.
    /// This enables `match result { Result.Ok => ... Result.Err => ... }` to work
    /// even when the matched value comes from a function return (which is not
    /// explicitly wrapped in Result.Ok at the runtime level).
    EnsureResult { dest: RegisterId, value: RegisterId },

    // === Collection Operations ===
    /// Create vector from consecutive registers
    MakeVec {
        dest: RegisterId,
        elements_start: RegisterId,
        count: u16,
    },

    /// Create a map from `count` entries in consecutive registers, a key
    /// then its value: a map literal's entries, inserted in order at the
    /// map's full size. A later key replaces an earlier one's value where it
    /// stands.
    MakeMap {
        dest: RegisterId,
        entries_start: RegisterId,
        count: u16,
    },

    /// Push a value onto a vector (modifies vec in place)
    VecPush { vec: RegisterId, value: RegisterId },

    /// Create vector from consecutive registers with spread support
    /// Elements marked in spread_mask are Vec values that should be flattened into the result
    MakeVecWithSpread {
        dest: RegisterId,
        elements_start: RegisterId,
        count: u16,
        spread_mask: u64, // Bitmask: bit i = 1 means element i should be spread
    },

    /// Set element in vector/map
    SetElement {
        collection: RegisterId,
        index: RegisterId,
        value: RegisterId,
    },

    /// Merge source map into destination map
    MergeMaps {
        dest: RegisterId,
        source: RegisterId,
    },

    // === Variable Operations ===
    /// Load variable by name from current scope chain
    LoadVar {
        dest: RegisterId,
        var_name: ConstantId,
    },

    /// Load variable by name, or use default value if variable doesn't exist
    LoadVarOrDefault {
        dest: RegisterId,
        var_name: ConstantId,
        default_value: ConstantId,
    },

    /// Store value into variable in current scope
    StoreVar {
        var_name: ConstantId,
        value: RegisterId,
    },

    /// Set current namespace for variable storage
    SetNamespace { namespace: ConstantId },

    /// Load variable from specific namespace
    LoadGlobal {
        dest: RegisterId,
        namespace: ConstantId,
        var_name: ConstantId,
    },

    /// Store value into global variable
    StoreGlobal {
        namespace: ConstantId,
        var_name: ConstantId,
        value: RegisterId,
    },

    /// Load variable from specific scope depth (for closures)
    LoadScoped {
        dest: RegisterId,
        var_name: ConstantId,
        scope_depth: u16,
    },

    /// Store variable at specific scope depth
    StoreScoped {
        var_name: ConstantId,
        value: RegisterId,
        scope_depth: u16,
    },

    /// Deferred variable expression for parallel flow execution
    /// The thunk register contains a LambdaInfo that will be evaluated in parallel
    DeferredVarExpr {
        var_name: ConstantId,
        /// Register containing the thunk (zero-arg lambda) to evaluate
        thunk: RegisterId,
    },

    // === Scope Management ===
    /// Enter a new lexical scope (function, lambda, flow)
    EnterScope { scope_type: ScopeType },

    /// Exit current lexical scope and restore previous scope
    ExitScope,

    /// Capture variables from outer scope (for closures)
    CaptureVar {
        dest: RegisterId,
        var_name: ConstantId,
        scope_depth: u16,
    },

    /// Return immediately if the source register contains an error value
    /// Used for error propagation in constructors
    ReturnIfErr { src: RegisterId },

    // === Error Capture (for `!` raw operator) ===
    /// Begin error capture mode: convert runtime errors to {"error": message}
    BeginErrorCapture,
    /// End error capture mode
    EndErrorCapture,
    /// Wrap a value as an Ok result map: {"ok": src}
    WrapOk { dest: RegisterId, src: RegisterId },

    // === Lexical Type System ===
    /// Register a local type implementation in the current scope
    RegisterLocalImplementation {
        source_type: ConstantId,
        target_type: ConstantId,
        implementation_function_name: ConstantId,
    },

    /// No longer emitted: a type declared in a body has a name of its own
    /// (see `compiler::local_names`). Older bytecode's are skipped.
    RegisterLocalType {
        type_name: ConstantId,
        constructor_function_name: ConstantId,
    },

    // === Constraints ===
    /// Check `src` against a `where` constraint. `spec` is a constant map
    /// describing the boundary and the constrained type. `dest` gets the
    /// value (converted when an exact numeric conversion applies) or a
    /// `Result.Err` holding a `ConstraintError`; an `Err` in `src` passes
    /// through unchanged. With `test`, `dest` gets a `Bool` instead.
    CheckConstraint {
        dest: RegisterId,
        src: RegisterId,
        spec: ConstantId,
        test: bool,
    },
    /// The next call to `function_id` passes arguments that already satisfy
    /// its parameters' constraints: bit `i` for parameter `i`. Its prologue
    /// skips those checks.
    ProvenArgs { function_id: FunctionId, mask: u64 },
    /// Check parameter `var_name` against a primitive annotation. A value
    /// whose kind is in `mask` passes as it is, and with `each`, a variadic
    /// parameter's values are checked instead. Any other value takes the
    /// checked path with `spec`, which may rebind it to an exactly converted
    /// number; a failure returns the `ConstraintError` from the function.
    CheckParam {
        var_name: ConstantId,
        spec: ConstantId,
        mask: u32,
        each: bool,
    },
}

/// The runtime kinds a primitive parameter annotation accepts, as a mask for
/// `CheckParam`.
pub mod param_mask {
    use crate::val::Val;

    pub const NULL: u32 = 1;
    pub const BOOL: u32 = 1 << 1;
    pub const INT: u32 = 1 << 2;
    pub const DEC: u32 = 1 << 3;
    pub const STR: u32 = 1 << 4;
    pub const VEC: u32 = 1 << 5;
    pub const MAP: u32 = 1 << 6;
    pub const BYTES: u32 = 1 << 7;
    pub const BYTE: u32 = 1 << 8;

    /// Whether `value`'s kind is in `mask`, reading it in place. A tagged
    /// value is in no mask: whether a record, a newtype or a variant fits
    /// depends on its type (see `VirtualMachine::check_param_value`), so it
    /// always takes the checked path.
    #[inline]
    pub fn accepts(value: &Val, mask: u32) -> bool {
        let bit = match value {
            Val::Null => NULL,
            Val::Bool(_) => BOOL,
            Val::Int(_) => INT,
            Val::Dec(_) => DEC,
            Val::Str(_) => STR,
            Val::Vec(_) => VEC,
            Val::Map(map) if crate::val::tagged_type_name(map).is_some() => return false,
            Val::Map(_) => MAP,
            Val::Bytes(_) => BYTES,
            Val::Byte(_) => BYTE,
            Val::Box(_) => return false,
        };
        mask & bit != 0
    }

    /// `accepts` for a `CheckParam`: with `each`, of each value in a Vec.
    #[inline]
    pub fn passes(value: &Val, mask: u32, each: bool) -> bool {
        if !each {
            return accepts(value, mask);
        }
        matches!(value, Val::Vec(items) if items.iter().all(|item| accepts(item, mask)))
    }
}

/// What a declared type is, for runtime checks that must tell a record from
/// a newtype or an enum variant. All three are tagged Maps: a record is
/// `{$type, $val: Map}`, a newtype `{$type, $val: <base value>}`, a variant
/// `{$type: "E.V", $val}` or, without a payload, `{$type: "E.V"}`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum TypeKind {
    /// A record, `T type { ... }`, a marker with no fields included.
    Struct {
        /// The type info its default constructor builds from (`$fields`,
        /// `$checks`, `$required`, `$all_fields`; see
        /// `Compiler::build_type_info`), when it has one.
        info: Option<ConstantId>,
    },
    /// An enum, by its variants' names. Its values are its variants.
    Enum { variants: Vec<String> },
    /// A variant of the enum `enum_name`, with its payload's annotation, or
    /// `None` for a unit variant.
    Variant {
        enum_name: String,
        payload: Option<String>,
    },
    /// A type over a built-in one, directly or through other such types
    /// (`Meters type Int`, `Tags type Vec<Str>`, `Dist type Meters`, `Box
    /// type Any`). Its values are tagged; `base` is the built-in annotation
    /// they hold (`Int`, `Vec<Str>`, `Int | Str`, `Any`).
    Newtype { base: String },
    /// A type that names another one: a refinement or alias whose values
    /// stay plain (`Pos type Int where …` has the target `Int`), or an alias
    /// of a declared type, by its qualified name.
    Alias { target: String },
    /// A union, whose members are annotations with declared types qualified
    /// (`Order type Draft | Paid`, `Fruit type "apple" | "pear"`).
    Union { members: Vec<String> },
}

/// A declared type's kind, and how it was declared.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TypeMeta {
    pub kind: TypeKind,
    /// Declared with a `where` clause.
    pub refined: bool,
    /// Declared `open`: an open enum or literal union.
    pub open: bool,
}

/// How a runtime check reads a value by its tag (see
/// `BytecodeProgram::tag_class`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TagClass {
    /// A record, or a type naming one: a structural `Map`.
    Record,
    /// A type over a built-in one: its `$val` is a value of that type.
    Newtype,
    /// An enum variant, or an `Err`/`Ok`.
    Variant,
    /// A tag no check reads through: a function alias, a union's or an
    /// enum's own name.
    Other,
    /// A tag no declaration in this program names.
    Unknown,
}

/// Constant pool entry for storing literal values
/// Uses Val directly to leverage Hot's rich type system
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum Constant {
    /// Direct Val storage for maximum compatibility.
    /// Routed through TaggedVal: Val's own serde is JSON-only.
    Val(#[serde(with = "crate::lang::cache::ast_cache::tagged_val_serde")] crate::val::Val),
    /// Function reference (for deferred function calls) — Arc<str> for cheap cloning
    FunctionRef(Arc<str>),
    /// Type reference (for type checking) — Arc<str> for cheap cloning
    TypeRef(Arc<str>),
    /// Variant union type reference with variants
    VariantTypeRef(crate::lang::refs::TypeRef),
    /// String reference (for branch names, type names in instructions, etc.) — Arc<str> for cheap cloning
    StringRef(Arc<str>),
}

/// A `FunctionInfo::param_types` entry for a parameter whose argument a call
/// checks or converts by its declared type (dispatch, implicit arrows), which
/// code that runs the body without the call must not skip.
pub const DECLARED_PARAM_TYPE: TypeId = 1;

/// Function metadata for efficient dispatch
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct FunctionInfo {
    /// Function name for debugging
    pub name: String,
    /// Namespace where function is defined
    pub namespace: String,
    /// Parameter count
    pub arity: u8,
    /// Whether function has variadic parameters
    pub is_variadic: bool,
    /// Parameter names for proper variable binding
    pub param_names: Vec<String>,
    /// Per parameter, [`DECLARED_PARAM_TYPE`] when a call checks or converts
    /// its argument by its declared type before the body runs (a type other
    /// than `Any` or a built-in one, which the body's `CheckParam` checks),
    /// else 0.
    pub param_types: Vec<TypeId>,
    /// Return type
    pub return_type: TypeId,
    /// Whether parameters should be lazily evaluated
    pub lazy_params: Vec<bool>,
    /// Flow type if this function is defined as a flow (e.g., `fn cond`, `fn parallel`)
    /// None means serial (default), Some means a specific flow type
    pub flow_type: Option<FlowType>,
    /// Bytecode instructions for this function
    pub instructions: Vec<Instruction>,
    /// Number of registers needed for execution
    pub register_count: u32,
    /// What each instruction may move instead of copy: one entry of
    /// `lang::moves::flag` bits per instruction. Used only when its length
    /// is that of `instructions`; empty means nothing is moved.
    #[serde(default)]
    pub moves: Vec<u8>,
    /// Source location where function is defined
    pub source: Option<SourceLocation>,
}

/// Lazily-computed cache of a lambda's structural hash (parameters,
/// instructions, captures, ...). The JIT keys compiled lambdas by this hash;
/// computing it hashed the entire instruction list on every lambda call.
/// 0 means "not computed yet" (the hasher result is remapped away from 0).
#[derive(Debug, Default)]
pub struct LambdaHashCache(std::sync::atomic::AtomicU64);

impl Clone for LambdaHashCache {
    fn clone(&self) -> Self {
        // Structural fields are immutable after construction, so the cached
        // hash stays valid across clones (closure capture clones only mutate
        // `closure_env`, which is not part of the hash).
        Self(std::sync::atomic::AtomicU64::new(
            self.0.load(std::sync::atomic::Ordering::Relaxed),
        ))
    }
}

impl LambdaHashCache {
    pub fn get_or_compute(&self, compute: impl FnOnce() -> u64) -> u64 {
        let cached = self.0.load(std::sync::atomic::Ordering::Relaxed);
        if cached != 0 {
            return cached;
        }
        // Reserve 0 as the "unset" sentinel.
        let hash = compute().max(1);
        self.0.store(hash, std::sync::atomic::Ordering::Relaxed);
        hash
    }
}

/// A lambda as it is written and stored: every field of [`LambdaInfo`], flat.
/// A lambda is built from one, and serialized as one, so the stored form
/// doesn't depend on how [`LambdaInfo`] holds its fields.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct LambdaParts {
    /// Parameter names for binding
    pub parameters: Vec<String>,
    /// Bytecode instructions for lambda body
    pub instructions: Vec<Instruction>,
    /// Number of registers needed for execution
    pub register_count: u32,
    /// What each instruction may move instead of copy, as
    /// `FunctionInfo::moves`. Derived from `instructions`, so it is not part
    /// of equality or of the structural hash.
    #[serde(default)]
    pub moves: Vec<u8>,
    /// Variables captured from outer scope
    pub capture_vars: Vec<String>,
    /// Closure environment (captured variable values)
    #[serde(with = "crate::lang::cache::ast_cache::tagged_val_map_serde")]
    pub closure_env: AHashMap<String, crate::val::Val>,
    /// Namespace where this lambda was defined (for lexical scoping)
    pub defining_namespace: String,
    /// Whether this lambda represents a lazy parameter (should not be auto-evaluated)
    #[serde(default)]
    pub is_lazy_param: bool,
    /// Lazily-computed structural hash (see `LambdaHashCache`). Not part of
    /// equality/ordering/hashing; skipped in serialization.
    #[serde(skip)]
    pub structural_hash_cache: LambdaHashCache,
    /// The frames this lambda was created in, set when the VM creates it.
    /// Its calls look names up there rather than in their caller's frames.
    /// Runtime-only: not part of equality, hashing or serialization.
    #[serde(skip)]
    pub defining_frame: Option<FrameLink>,
    /// Which parameters are declared `Result`. Such a parameter receives its
    /// argument as it is, an Err included; any other parameter consumes it.
    #[serde(default)]
    pub result_params: Vec<bool>,
    /// For a function declared in a body that has more than one signature,
    /// a variadic one, or a body that calls itself in tail position: the
    /// name its signatures are registered under.
    /// A call of the lambda goes to the signature a call of a function of
    /// that name would (see `Vm::execute_lambda_args`); the other fields
    /// describe its first signature. `None` for any other lambda.
    #[serde(default)]
    pub overloads: Option<String>,
}

/// What every copy of a lambda has in common: its code, and what the
/// compiler worked out about it.
#[derive(Debug, Clone)]
pub struct LambdaCode {
    /// Parameter names for binding
    pub parameters: Vec<String>,
    /// Bytecode instructions for lambda body
    pub instructions: Vec<Instruction>,
    /// Number of registers needed for execution
    pub register_count: u32,
    /// What each instruction may move instead of copy, as
    /// `FunctionInfo::moves`. Derived from `instructions`, so it is not part
    /// of equality or of the structural hash.
    pub moves: Vec<u8>,
    /// Variables captured from outer scope
    pub capture_vars: Vec<String>,
    /// Namespace where this lambda was defined (for lexical scoping)
    pub defining_namespace: String,
    /// Whether this lambda represents a lazy parameter (should not be auto-evaluated)
    pub is_lazy_param: bool,
    /// Which parameters are declared `Result`. Such a parameter receives its
    /// argument as it is, an Err included; any other parameter consumes it.
    pub result_params: Vec<bool>,
    /// For a function declared in a body that has more than one signature,
    /// a variadic one, or a body that calls itself in tail position: the
    /// name its signatures are registered under.
    /// A call of the lambda goes to the signature a call of a function of
    /// that name would (see `Vm::execute_lambda_args`); the other fields
    /// describe its first signature. `None` for any other lambda.
    pub overloads: Option<String>,
}

/// Lambda function information: its code, which its copies share, and what
/// each copy has of its own. The code's fields read as fields of the lambda
/// (`lambda.parameters`).
///
/// A lambda is copied whenever it is read from a variable or created from
/// its constant, so a copy must not copy the code.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(from = "LambdaParts", into = "LambdaParts")]
pub struct LambdaInfo {
    code: std::sync::Arc<LambdaCode>,
    /// Closure environment (captured variable values)
    pub closure_env: AHashMap<String, crate::val::Val>,
    /// Lazily-computed structural hash (see `LambdaHashCache`). Not part of
    /// equality/ordering/hashing; skipped in serialization.
    pub structural_hash_cache: LambdaHashCache,
    /// The frames this lambda was created in, set when the VM creates it.
    /// Its calls look names up there rather than in their caller's frames.
    /// Runtime-only: not part of equality, hashing or serialization.
    pub defining_frame: Option<FrameLink>,
    /// The declarations of the call that made this closure, when its code
    /// reaches one the call hadn't made yet (see [`Family`]). Runtime-only,
    /// as `defining_frame` is: a closure that is serialized comes back
    /// without it.
    pub family: Option<Arc<Family>>,
}

impl std::ops::Deref for LambdaInfo {
    type Target = LambdaCode;

    fn deref(&self) -> &LambdaCode {
        &self.code
    }
}

impl From<LambdaParts> for LambdaInfo {
    fn from(parts: LambdaParts) -> Self {
        Self {
            code: std::sync::Arc::new(LambdaCode {
                parameters: parts.parameters,
                instructions: parts.instructions,
                register_count: parts.register_count,
                moves: parts.moves,
                capture_vars: parts.capture_vars,
                defining_namespace: parts.defining_namespace,
                is_lazy_param: parts.is_lazy_param,
                result_params: parts.result_params,
                overloads: parts.overloads,
            }),
            closure_env: parts.closure_env,
            structural_hash_cache: parts.structural_hash_cache,
            defining_frame: parts.defining_frame,
            family: None,
        }
    }
}

impl From<LambdaInfo> for LambdaParts {
    fn from(lambda: LambdaInfo) -> Self {
        let code = std::sync::Arc::unwrap_or_clone(lambda.code);
        Self {
            parameters: code.parameters,
            instructions: code.instructions,
            register_count: code.register_count,
            moves: code.moves,
            capture_vars: code.capture_vars,
            closure_env: lambda.closure_env,
            defining_namespace: code.defining_namespace,
            is_lazy_param: code.is_lazy_param,
            structural_hash_cache: lambda.structural_hash_cache,
            defining_frame: lambda.defining_frame,
            result_params: code.result_params,
            overloads: code.overloads,
        }
    }
}

impl LambdaInfo {
    /// The lambda's code, to change: this copy's own from then on.
    pub fn code_mut(&mut self) -> &mut LambdaCode {
        std::sync::Arc::make_mut(&mut self.code)
    }

    /// The lambda's code, to read while this copy's own fields change.
    pub fn code(&self) -> std::sync::Arc<LambdaCode> {
        std::sync::Arc::clone(&self.code)
    }

    /// Whether `other` is a copy of the same lambda's code.
    pub fn shares_code_with(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.code, &other.code)
    }
}

impl LambdaInfo {
    /// Whether parameter `index` receives its argument as it is.
    pub fn keeps_param(&self, index: usize) -> bool {
        self.result_params.get(index).copied().unwrap_or(false)
    }
}

/// Whether a parameter annotation declares a `Result`: `Result`,
/// `::hot::type/Result`, a variant such as `Result.Err`, optionally `?`.
pub fn is_result_annotation(annotation: &str) -> bool {
    let base = annotation.trim().trim_end_matches('?');
    let base = base.strip_prefix("::hot::type/").unwrap_or(base);
    base == "Result" || base.starts_with("Result.") || base.starts_with("Result<")
}

/// Where a lambda was created: the innermost scope at the time, and the frame
/// of the top-level function call it was in, each as (stack index, frame id).
/// A lookup follows the link only while the frame at that index still has
/// that id, that is, while the defining call hasn't returned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameLink {
    pub scope: (usize, u64),
    pub boundary: Option<(usize, u64)>,
}

impl FrameLink {
    /// Deterministic link to the root global namespace scope (`scope_stack[0]`),
    /// which always carries `frame_id = 0`. Linking top-level lambdas here ensures
    /// name lookups skip all caller frames identically to full execution.
    pub const TOP_LEVEL: Self = Self {
        scope: (0, 0),
        boundary: None,
    };
}

/// What a [`Family`] knows of a function or type declared in a body.
#[derive(Clone)]
pub enum FamilyMember {
    /// Its value: the declaration has run.
    Declared(crate::val::Val),
    /// What stands in for it on another VM, which got code of the call
    /// before the declaration ran.
    StandIn(crate::val::Val),
}

/// The functions and types one call of a body has declared, for the closures
/// that call made before a declaration their code reaches. Such a closure
/// holds the record, not a copy of what is in it, so it finds a later
/// declaration wherever it has gone by then: out of the call, into a
/// collection, to another VM. `parent` is the record of the call whose code
/// that body was written in.
///
/// Only a call that makes such a closure has one.
///
/// A record holds its members and a closure holds its record, so a member
/// must not hold a closure of the record it is in, of one above it, or of
/// one below either: none of them would ever be freed. A closure inside a
/// member (one the member captured, in a variable or in a collection there)
/// holds `Family::held(n)` in place of the record `n` above the member's
/// while the member is stored, and the record again in what `find` gives.
/// The records between that one and the closure's own are copies for the
/// member: a copy shares what its call declared (`same`).
pub struct Family {
    /// A body declares a handful, so a list does.
    members: Arc<parking_lot::Mutex<Vec<Member>>>,
    parent: Option<Arc<Family>>,
}

struct Member {
    /// The name the declaration has in its namespace (`b@f`).
    name: Box<str>,
    known: FamilyMember,
    /// Whether closures in `known` hold `Family::held(n)` for a record.
    relinked: bool,
}

impl fmt::Debug for Family {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Family({} declared)", self.members.lock().len())
    }
}

impl Family {
    /// The longest collection of a member that is looked into for closures
    /// of the member's records. A closure in a longer one keeps its record.
    const HELD_VALUES: usize = 4096;

    /// How many values of a member are looked at in all. A member that
    /// holds more is stored as it is.
    const LOOKED_AT: usize = 4 * Self::HELD_VALUES;

    /// How many records, the member's own and those above it, a stored
    /// closure can hold a stand-in for.
    const HELD_ABOVE: usize = 8;

    pub fn new(parent: Option<Arc<Family>>) -> Arc<Self> {
        Arc::new(Self {
            members: Arc::default(),
            parent,
        })
    }

    /// What a closure inside a member holds in place of the record `above`
    /// the one the member is in. It is never read: `find` puts the record
    /// back.
    fn held(above: usize) -> Option<&'static Arc<Family>> {
        static HELD: std::sync::LazyLock<Vec<Arc<Family>>> = std::sync::LazyLock::new(|| {
            (0..Family::HELD_ABOVE).map(|_| Family::new(None)).collect()
        });
        HELD.get(above)
    }

    pub fn parent(&self) -> Option<&Arc<Family>> {
        self.parent.as_ref()
    }

    /// Whether `other` is the record of the same call: this one or a copy.
    pub fn same(&self, other: &Family) -> bool {
        Arc::ptr_eq(&self.members, &other.members)
    }

    /// Whether nothing was declared or stood in for here.
    pub fn is_empty(&self) -> bool {
        self.members.lock().is_empty()
    }

    /// Whether the call has declared `name`.
    pub fn holds(&self, name: &str) -> bool {
        self.members.lock().iter().any(|member| {
            &*member.name == name && matches!(member.known, FamilyMember::Declared(_))
        })
    }

    /// The call declared `name`.
    pub fn declare(&self, name: &str, value: crate::val::Val) {
        self.set(name, FamilyMember::Declared(value), |_| true);
    }

    /// `value` stands in for `name` until the call declares it.
    pub fn stand_in(&self, name: &str, value: crate::val::Val) {
        self.set(name, FamilyMember::StandIn(value), |known| {
            matches!(known, FamilyMember::StandIn(_))
        });
    }

    fn set(&self, name: &str, to: FamilyMember, replaces: impl Fn(&FamilyMember) -> bool) {
        let stored = |family: &Family| self.stored(family);
        let (known, relinked) = match &to {
            FamilyMember::Declared(value) | FamilyMember::StandIn(value) => {
                match Self::relinked(value, &stored) {
                    Some(value) => (
                        match to {
                            FamilyMember::Declared(_) => FamilyMember::Declared(value),
                            FamilyMember::StandIn(_) => FamilyMember::StandIn(value),
                        },
                        true,
                    ),
                    None => (to, false),
                }
            }
        };
        let mut members = self.members.lock();
        match members.iter_mut().find(|member| &*member.name == name) {
            Some(member) => {
                if replaces(&member.known) {
                    member.known = known;
                    member.relinked = relinked;
                }
            }
            None => members.push(Member {
                name: name.into(),
                known,
                relinked,
            }),
        }
    }

    /// What this record, or failing that the nearest one above it, knows of
    /// `name`, with the record that knows it. A stand-in gives way to what
    /// any of them knows of the declaration itself.
    pub fn find(self: &Arc<Self>, name: &str) -> Option<(FamilyMember, Arc<Family>)> {
        let mut stand_in = None;
        let mut family = self;
        loop {
            let known = family
                .members
                .lock()
                .iter()
                .find(|member| &*member.name == name)
                .map(|member| (member.known.clone(), member.relinked));
            let found = |held: &Family| family.found(held);
            let known = known.map(|(known, relinked)| match known {
                _ if !relinked => known,
                FamilyMember::Declared(value) => {
                    FamilyMember::Declared(Self::relinked(&value, &found).unwrap_or(value))
                }
                FamilyMember::StandIn(value) => {
                    FamilyMember::StandIn(Self::relinked(&value, &found).unwrap_or(value))
                }
            });
            match known {
                Some(FamilyMember::StandIn(_)) if stand_in.is_none() => {
                    stand_in = known.map(|known| (known, Arc::clone(family)));
                }
                Some(FamilyMember::StandIn(_)) | None => {}
                Some(known) => return Some((known, Arc::clone(family))),
            }
            match &family.parent {
                Some(parent) => family = parent,
                None => return stand_in,
            }
        }
    }

    /// What a closure in a member of this record holds for `family`, when
    /// that is this record or one above it.
    fn stored(&self, family: &Family) -> Option<Arc<Family>> {
        let mut above = Some(self);
        for held in 0..Self::HELD_ABOVE {
            let record = above?;
            if record.same(family) {
                return Self::held(held).cloned();
            }
            above = record.parent.as_deref();
        }
        None
    }

    /// The record that `held` stands for in a member found in this one.
    fn found(self: &Arc<Self>, held: &Family) -> Option<Arc<Family>> {
        let mut above = Some(self);
        for index in 0..Self::HELD_ABOVE {
            let record = above?;
            if Self::held(index).is_some_and(|known| std::ptr::eq(&**known, held)) {
                return Some(Arc::clone(record));
            }
            above = record.parent.as_ref();
        }
        None
    }

    /// `family` with what `to` gives in place of it, or in place of the
    /// nearest record above it that `to` gives one for: the records below
    /// that one are copied onto it.
    fn rechained(
        family: &Arc<Family>,
        to: &dyn Fn(&Family) -> Option<Arc<Family>>,
    ) -> Option<Arc<Family>> {
        if let Some(to) = to(family) {
            return Some(to);
        }
        let parent = Self::rechained(family.parent.as_ref()?, to)?;
        Some(Arc::new(Self {
            members: Arc::clone(&family.members),
            parent: Some(parent),
        }))
    }

    /// `value` with the record of each closure in it changed by `to`
    /// (`rechained`): the closure itself, those it captured, those in the
    /// collections it captured. `None` when none changes, or when `value`
    /// holds more than `LOOKED_AT` values: then it is left whole, so what
    /// `find` looks through is what `set` did.
    fn relinked(
        value: &crate::val::Val,
        to: &dyn Fn(&Family) -> Option<Arc<Family>>,
    ) -> Option<crate::val::Val> {
        let mut left = Self::LOOKED_AT;
        let relinked = Self::relinked_within(value, to, 0, &mut left);
        if left == 0 { None } else { relinked }
    }

    fn relinked_within(
        value: &crate::val::Val,
        to: &dyn Fn(&Family) -> Option<Arc<Family>>,
        depth: usize,
        left: &mut usize,
    ) -> Option<crate::val::Val> {
        use crate::val::Val;
        if *left == 0 || depth > 32 {
            *left = 0;
            return None;
        }
        *left -= 1;
        match value {
            Val::Box(boxed) => {
                let lambda = boxed.as_any().downcast_ref::<LambdaInfo>()?;
                let family = lambda
                    .family
                    .as_ref()
                    .and_then(|family| Self::rechained(family, to));
                let mut changed: Vec<(String, Val)> = Vec::new();
                for (name, held) in &lambda.closure_env {
                    if let Some(held) = Self::relinked_within(held, to, depth + 1, left) {
                        changed.push((name.clone(), held));
                    }
                }
                if family.is_none() && changed.is_empty() {
                    return None;
                }
                let mut lambda = lambda.clone();
                if family.is_some() {
                    lambda.family = family;
                }
                lambda.closure_env.extend(changed);
                Some(Val::Box(Box::new(lambda)))
            }
            Val::Vec(items) if items.len() <= Self::HELD_VALUES => {
                let mut changed = None;
                for (index, item) in items.iter().enumerate() {
                    if let Some(item) = Self::relinked_within(item, to, depth + 1, left) {
                        Arc::make_mut(changed.get_or_insert_with(|| Arc::clone(items)))[index] =
                            item;
                    }
                    if *left == 0 {
                        break;
                    }
                }
                changed.map(Val::Vec)
            }
            Val::Map(entries) if entries.len() <= Self::HELD_VALUES => {
                let mut changed = None;
                for (key, item) in entries.iter() {
                    if let Some(item) = Self::relinked_within(item, to, depth + 1, left) {
                        Arc::make_mut(changed.get_or_insert_with(|| Arc::clone(entries)))
                            .insert(key.clone(), item);
                    }
                    if *left == 0 {
                        break;
                    }
                }
                changed.map(Val::Map)
            }
            _ => None,
        }
    }
}

impl BytecodeProgram {
    /// The bodies a call of `lambda` may run: its instructions and, for a
    /// lambda with overloads, those of each of its signatures.
    pub fn lambda_bodies<'a>(
        &'a self,
        lambda: &'a LambdaInfo,
    ) -> impl Iterator<Item = &'a [Instruction]> + 'a {
        let overloads = lambda.overloads.as_deref();
        let signatures = if overloads.is_some() {
            self.functions.len()
        } else {
            0
        };
        std::iter::once(lambda.instructions.as_slice()).chain(
            self.functions
                .iter()
                .take(signatures)
                .filter(move |function| Some(function.name.as_str()) == overloads)
                .map(|function| function.instructions.as_slice()),
        )
    }
}

impl PartialEq for LambdaInfo {
    fn eq(&self, other: &Self) -> bool {
        // Copies of one lambda differ only in what equality leaves out.
        if self.shares_code_with(other) {
            return true;
        }
        self.parameters == other.parameters
            && self.instructions == other.instructions
            && self.register_count == other.register_count
            && self.capture_vars == other.capture_vars
            && self.defining_namespace == other.defining_namespace
            && self.result_params == other.result_params
            && self.overloads == other.overloads
        // Skip closure_env comparison for now
    }
}

impl Eq for LambdaInfo {}

impl std::hash::Hash for LambdaInfo {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.parameters.hash(state);
        self.instructions.hash(state);
        self.register_count.hash(state);
        self.capture_vars.hash(state);
        self.result_params.hash(state);
        self.overloads.hash(state);
        // Skip closure_env for hashing
    }
}

impl PartialOrd for LambdaInfo {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for LambdaInfo {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.parameters
            .cmp(&other.parameters)
            .then_with(|| self.instructions.cmp(&other.instructions))
            .then_with(|| self.register_count.cmp(&other.register_count))
            .then_with(|| self.capture_vars.cmp(&other.capture_vars))
            .then_with(|| self.result_params.cmp(&other.result_params))
            .then_with(|| self.overloads.cmp(&other.overloads))
        // Skip closure_env for ordering
    }
}

impl std::fmt::Display for LambdaInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Lambda({} params, {} instructions, {} captured)",
            self.parameters.len(),
            self.instructions.len(),
            self.capture_vars.len()
        )
    }
}

/// Variable information in namespace registry
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct VariableInfo {
    /// Variable name
    pub name: String,
    /// Variable type (Function, Value, Type, etc.)
    pub var_type: VariableType,
    /// Metadata associated with the variable
    #[serde(with = "crate::lang::cache::ast_cache::tagged_val_opt_serde")]
    pub metadata: Option<crate::val::Val>,
    /// Function ID if this is a function
    pub function_id: Option<FunctionId>,
}

/// Type of variable in the namespace
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub enum VariableType {
    /// Regular function
    Function,
    /// Type constructor
    TypeConstructor,
    /// Regular value/variable
    Value,
    /// Core function (auto-imported)
    CoreFunction,
}

/// Namespace information in registry
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct NamespaceInfo {
    /// Namespace path (e.g., "::hot::test")
    pub path: String,
    /// Variables in this namespace
    pub variables: IndexMap<String, VariableInfo>,
}

/// Complete namespace registry for independence
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct NamespaceRegistry {
    /// All namespaces indexed by path
    pub namespaces: IndexMap<String, NamespaceInfo>,
    /// Quick lookup for test functions
    pub test_functions: Vec<String>, // Fully qualified names like "::hot::test::walk/test-untype-simple"
}

impl Default for NamespaceRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl NamespaceRegistry {
    /// Create a new empty registry
    pub fn new() -> Self {
        Self {
            namespaces: IndexMap::new(),
            test_functions: Vec::new(),
        }
    }

    /// Add a namespace to the registry
    pub fn add_namespace(&mut self, path: String) {
        if !self.namespaces.contains_key(&path) {
            self.namespaces.insert(
                path.clone(),
                NamespaceInfo {
                    path: path.clone(),
                    variables: IndexMap::new(),
                },
            );
        }
    }

    /// Add a variable to a namespace
    pub fn add_variable(&mut self, namespace_path: &str, var_info: VariableInfo) {
        self.add_variable_with_key(namespace_path, &var_info.name.clone(), var_info);
    }

    /// Add a variable to a namespace with a specific lookup key
    /// This is used when the lookup key differs from the full path stored in var_info.name
    /// (e.g., for imports where "Media" should map to "::hot::media/Media")
    pub fn add_variable_with_key(
        &mut self,
        namespace_path: &str,
        key: &str,
        var_info: VariableInfo,
    ) {
        self.add_namespace(namespace_path.to_string());
        if let Some(namespace) = self.namespaces.get_mut(namespace_path) {
            // If this is a test function, add it to the quick lookup
            if matches!(var_info.var_type, VariableType::Function)
                && let Some(metadata) = &var_info.metadata
                && is_test_metadata(metadata)
            {
                let full_name = format!("{}/{}", namespace_path, key);
                self.test_functions.push(full_name);
            }
            namespace.variables.insert(key.to_string(), var_info);
        }
    }

    /// Get all namespace paths
    pub fn get_namespace_paths(&self) -> Vec<String> {
        self.namespaces.keys().cloned().collect()
    }

    /// Get all functions in a namespace
    pub fn get_functions_in_namespace(&self, namespace_path: &str) -> Vec<&VariableInfo> {
        if let Some(namespace) = self.namespaces.get(namespace_path) {
            namespace
                .variables
                .values()
                .filter(|var| {
                    matches!(
                        var.var_type,
                        VariableType::Function | VariableType::CoreFunction
                    )
                })
                .collect()
        } else {
            Vec::new()
        }
    }

    /// Whether `namespace_path` declares a variable named `name`.
    ///
    /// A variable is filed under its name, so this is one lookup. An import
    /// is filed under its short name with its qualified target as the name
    /// (`add_variable_with_key`), so it is never found by its short name:
    /// the same answer as scanning every variable's `name`, which is what
    /// resolving each reference did before (linear in the namespace's size,
    /// so quadratic over a large namespace).
    pub fn has_variable_named(&self, namespace_path: &str, name: &str) -> bool {
        let Some(namespace) = self.namespaces.get(namespace_path) else {
            return false;
        };
        let found = namespace
            .variables
            .get(name)
            .is_some_and(|variable| variable.name == name);
        debug_assert_eq!(
            found,
            namespace
                .variables
                .values()
                .any(|variable| variable.name == name),
            "variable '{name}' of '{namespace_path}' is filed under another key"
        );
        found
    }

    /// Get all variables in a namespace
    pub fn get_variables(&self, namespace_path: &str) -> Option<Vec<&VariableInfo>> {
        self.namespaces
            .get(namespace_path)
            .map(|namespace| namespace.variables.values().collect())
    }

    /// Get all variables across all namespaces
    pub fn get_all_variables(&self) -> Vec<(&String, Vec<&VariableInfo>)> {
        self.namespaces
            .iter()
            .map(|(ns_path, namespace)| (ns_path, namespace.variables.values().collect()))
            .collect()
    }

    /// Get all test functions
    pub fn get_test_functions(&self) -> &Vec<String> {
        &self.test_functions
    }
}

/// Check if metadata indicates a test function
fn is_test_metadata(metadata: &crate::val::Val) -> bool {
    match metadata {
        crate::val::Val::Vec(vec) => vec
            .iter()
            .any(|item| matches!(item, crate::val::Val::Str(s) if &**s == "test")),
        crate::val::Val::Map(map) => map
            .get(&crate::val::Val::from("test"))
            .map(|v| matches!(v, crate::val::Val::Bool(true)))
            .unwrap_or(false),
        crate::val::Val::Str(s) => &**s == "test",
        _ => false,
    }
}

/// Source location mapping for runtime error reporting
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct SourceMap {
    /// Maps instruction pointer to source location
    pub instruction_locations: AHashMap<usize, SourceLocation>,
    /// Source file contents for pretty error reporting
    pub file_contents: AHashMap<String, String>,
}

/// Source location information for bytecode instructions
#[derive(
    Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub struct SourceLocation {
    pub file: Option<String>,
    pub line: usize,
    pub column: usize,
    pub position: usize,
    pub length: usize,
}

impl SourceMap {
    /// Create a new empty source map
    pub fn new() -> Self {
        Self {
            instruction_locations: AHashMap::new(),
            file_contents: AHashMap::new(),
        }
    }

    /// Add source location for an instruction
    pub fn add_location(&mut self, instruction_pointer: usize, location: SourceLocation) {
        self.instruction_locations
            .insert(instruction_pointer, location);
    }

    /// Add source file content
    pub fn add_file_content(&mut self, file_path: String, content: String) {
        self.file_contents.insert(file_path, content);
    }

    /// Get source location for an instruction pointer
    pub fn get_location(&self, instruction_pointer: usize) -> Option<&SourceLocation> {
        self.instruction_locations.get(&instruction_pointer)
    }

    /// Get source file content
    pub fn get_file_content(&self, file_path: &str) -> Option<&String> {
        self.file_contents.get(file_path)
    }
}

impl Default for SourceMap {
    fn default() -> Self {
        Self::new()
    }
}

/// Where the JIT keeps the code it shares between the VMs that run a program
/// (see `SharedJitCode`). The code lives as long as the program does. A copy
/// of the program starts with none: a copy is made to be changed.
#[derive(Default)]
pub struct JitShareSlot(std::sync::OnceLock<std::sync::Arc<dyn std::any::Any + Send + Sync>>);

impl JitShareSlot {
    pub(crate) fn get_or_init(
        &self,
        init: impl FnOnce() -> std::sync::Arc<dyn std::any::Any + Send + Sync>,
    ) -> &std::sync::Arc<dyn std::any::Any + Send + Sync> {
        self.0.get_or_init(init)
    }
}

impl Clone for JitShareSlot {
    fn clone(&self) -> Self {
        Self::default()
    }
}

impl fmt::Debug for JitShareSlot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(if self.0.get().is_some() {
            "JitShareSlot(shared)"
        } else {
            "JitShareSlot(empty)"
        })
    }
}

/// Compiled bytecode program
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct BytecodeProgram {
    /// Constant pool
    pub constants: Vec<Constant>,
    /// Function definitions
    pub functions: Vec<FunctionInfo>,
    /// Lambda definitions
    pub lambdas: Vec<LambdaInfo>,
    /// Global variable names (for debugging)
    pub global_names: Vec<String>,
    /// Entry point instructions (namespace initialization)
    pub entry_point: Vec<Instruction>,
    /// Number of registers needed for entry point
    pub entry_register_count: u32,
    /// Namespace registry for independence
    pub namespaces: NamespaceRegistry,
    /// Source map for runtime error reporting
    pub source_map: SourceMap,
    /// Types with `where` constraints: qualified type name and the constant
    /// holding its constraint spec. `CheckConstraint` specs refer to named
    /// types through this table.
    pub constraint_types: Vec<(String, ConstantId)>,
    /// Functions defined inside another function's body. A call to one sees
    /// its definer's locals; a call to any other function sees only its own
    /// frame, its namespace and core.
    pub local_functions: AHashSet<FunctionId>,
    /// For each function with a parameter declared `Result`, which ones are.
    /// Such a parameter receives its argument as it is, an Err included.
    pub result_params: AHashMap<FunctionId, Vec<bool>>,
    /// The functions declared in a body whose closure can run a call by
    /// its own code instead of through the function registered under its
    /// name, by that name: for each parameter, the type an argument must
    /// already have (empty for any). A call with other arguments needs what
    /// the function's dispatch does, such as an arrow or an arity error.
    #[serde(default)]
    pub direct_locals: AHashMap<String, Vec<String>>,
    /// Each declared type's kind, by qualified name: records, enums and
    /// their variants, newtypes, aliases and unions.
    pub type_meta: AHashMap<String, TypeMeta>,
    /// Content-hash index over `constants` so `add_constant` dedup is O(1)
    /// instead of a linear scan (which made pool construction quadratic on
    /// large programs). Values are candidate ids sharing a hash; equality is
    /// verified before reuse. Skipped in serde and rebuilt lazily, so
    /// deserialized programs stay correct (worst case: a few duplicate
    /// constants, never a wrong id).
    #[serde(skip)]
    constant_index: AHashMap<u64, Vec<ConstantId>>,
    /// Compiled code shared by the VMs that run this program.
    #[serde(skip)]
    pub(crate) jit_shared: JitShareSlot,
}

impl fmt::Display for FlowType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FlowType::Serial => write!(f, "serial"),
            FlowType::Parallel => write!(f, "parallel"),
            FlowType::Pipe => write!(f, "pipe"),
            FlowType::Cond => write!(f, "cond"),
            FlowType::CondAll => write!(f, "cond-all"),
            FlowType::Match => write!(f, "match"),
            FlowType::MatchAll => write!(f, "match-all"),
        }
    }
}

impl fmt::Display for FlowResultModifier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FlowResultModifier::One => write!(f, "one"),
            FlowResultModifier::Map => write!(f, "map"),
            FlowResultModifier::Vec => write!(f, "vec"),
        }
    }
}

impl fmt::Display for ScopeType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ScopeType::Function => write!(f, "function"),
            ScopeType::Lambda => write!(f, "lambda"),
            ScopeType::Flow => write!(f, "flow"),
            ScopeType::Namespace => write!(f, "namespace"),
        }
    }
}

impl fmt::Display for Instruction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Instruction::LoadConst { dest, constant } => {
                write!(f, "LOAD_CONST r{}, c{}", dest, constant)
            }
            Instruction::Move { dest, src } => write!(f, "MOVE r{}, r{}", dest, src),
            Instruction::LoadFunctionRef {
                dest,
                function_name,
            } => write!(f, "LOAD_FUNCTION_REF r{}, c{}", dest, function_name),
            Instruction::LoadTypeRef { dest, type_ref } => {
                write!(f, "LOAD_TYPE_REF r{}, c{}", dest, type_ref)
            }
            Instruction::BeginFlow {
                flow_type,
                result_modifier,
                source,
                ..
            } => {
                if source.is_some() {
                    write!(f, "BEGIN_FLOW {}|{} @source", flow_type, result_modifier)
                } else {
                    write!(f, "BEGIN_FLOW {}|{}", flow_type, result_modifier)
                }
            }
            Instruction::EndFlow { dest } => write!(f, "END_FLOW r{}", dest),
            Instruction::CondBranch { condition, target } => {
                write!(f, "COND_BRANCH r{}, {}", condition, target)
            }
            Instruction::CondBranchStart {
                branch_name,
                condition,
                skip_target,
            } => write!(
                f,
                "COND_BRANCH_START c{}, r{}, {}",
                branch_name, condition, skip_target
            ),
            Instruction::CondBranchEnd {
                branch_name,
                result,
            } => write!(f, "COND_BRANCH_END c{}, r{}", branch_name, result),
            Instruction::Pipe { dest, src } => write!(f, "PIPE r{}, r{}", dest, src),
            Instruction::DefineFunction { dest, function_id } => {
                write!(f, "DEFINE_FUNCTION r{}, f{}", dest, function_id)
            }
            Instruction::Add { dest, left, right } => {
                write!(f, "ADD r{}, r{}, r{}", dest, left, right)
            }
            Instruction::Sub { dest, left, right } => {
                write!(f, "SUB r{}, r{}, r{}", dest, left, right)
            }
            Instruction::Mul { dest, left, right } => {
                write!(f, "MUL r{}, r{}, r{}", dest, left, right)
            }
            Instruction::Eq { dest, left, right } => {
                write!(f, "EQ r{}, r{}, r{}", dest, left, right)
            }
            Instruction::StrEndsWith {
                dest,
                string,
                suffix,
            } => write!(f, "STR_ENDS_WITH r{}, r{}, r{}", dest, string, suffix),
            Instruction::StrStartsWith {
                dest,
                string,
                prefix,
            } => write!(f, "STR_STARTS_WITH r{}, r{}, r{}", dest, string, prefix),
            Instruction::Gt { dest, left, right } => {
                write!(f, "GT r{}, r{}, r{}", dest, left, right)
            }
            Instruction::Lt { dest, left, right } => {
                write!(f, "LT r{}, r{}, r{}", dest, left, right)
            }
            Instruction::Call {
                dest,
                function,
                args_start,
                args_count,
            } => write!(
                f,
                "CALL r{}, f{}, r{}..{}",
                dest,
                function,
                args_start,
                args_start + *args_count as u32
            ),
            Instruction::CallNative {
                dest,
                function,
                args_start,
                args_count,
            } => write!(
                f,
                "CALL_NATIVE r{}, f{}, r{}..{}",
                dest,
                function,
                args_start,
                args_start + *args_count as u32
            ),
            Instruction::CallLambda {
                dest,
                lambda,
                args_start,
                args_count,
            } => write!(
                f,
                "CALL_LAMBDA r{}, r{}, r{}..{}",
                dest,
                lambda,
                args_start,
                args_start + *args_count as u32
            ),
            Instruction::CallWithSpread {
                dest,
                function,
                args_start,
                args_count,
                spread_mask,
            } => write!(
                f,
                "CALL_WITH_SPREAD r{}, f{}, r{}..{}, mask={:#x}",
                dest,
                function,
                args_start,
                args_start + *args_count as u32,
                spread_mask
            ),
            Instruction::CallUserFunction {
                dest,
                function_id,
                args_start,
                args_count,
            } => write!(
                f,
                "CALL_USER_FUNCTION r{}, f{}, r{}..{}",
                dest,
                function_id,
                args_start,
                args_start + *args_count as u32
            ),
            Instruction::TailCall {
                function_id,
                args_start,
                args_count,
            } => write!(
                f,
                "TAILCALL f{}, r{}..{}",
                function_id,
                args_start,
                args_start + *args_count as u32
            ),
            Instruction::TemplateInterpolate {
                dest,
                parts_start,
                parts_count,
            } => write!(
                f,
                "TEMPLATE_INTERPOLATE r{}, r{}..{}",
                dest,
                parts_start,
                parts_start + *parts_count as u32
            ),
            Instruction::DotAccess {
                dest,
                object,
                property,
            } => write!(f, "DOT_ACCESS r{}, r{}, c{}", dest, object, property),
            Instruction::DotAccessOrDefault {
                dest,
                object,
                property,
                default_value,
            } => write!(
                f,
                "DOT_ACCESS_OR_DEFAULT r{}, r{}, c{}, c{}",
                dest, object, property, default_value
            ),
            Instruction::DynamicDotAccess {
                dest,
                object,
                property,
            } => write!(
                f,
                "DYNAMIC_DOT_ACCESS r{}, r{}, r{}",
                dest, object, property
            ),
            Instruction::DynamicDotSet {
                object,
                property,
                value,
                back,
            } => write!(
                f,
                "DYNAMIC_DOT_SET{} r{}, r{}, r{}",
                if *back { "_BACK" } else { "" },
                object,
                property,
                value
            ),
            Instruction::DotSet {
                object,
                property,
                value,
                back,
            } => write!(
                f,
                "DOT_SET{} r{}, c{}, r{}",
                if *back { "_BACK" } else { "" },
                object,
                property,
                value
            ),
            Instruction::VecAppend { vec, value } => {
                write!(f, "VEC_APPEND r{}, r{}", vec, value)
            }
            Instruction::GetTypePath { dest, value } => {
                write!(f, "GET_TYPE_PATH r{}, r{}", dest, value)
            }
            Instruction::CallLibBuiltin {
                dest,
                function,
                args,
            } => write!(f, "CALL_LIB_BUILTIN r{}, r{}, r{}", dest, function, args),
            Instruction::Jump { offset } => write!(f, "JUMP {}", offset),
            Instruction::JumpIf { condition, offset } => {
                write!(f, "JUMP_IF r{}, {}", condition, offset)
            }
            Instruction::JumpIfNot { condition, offset } => {
                write!(f, "JUMP_IF_NOT r{}, {}", condition, offset)
            }
            Instruction::Return { value } => write!(f, "RETURN r{}", value),
            Instruction::ExtractInnerVal { dest, src } => {
                write!(f, "EXTRACT_INNER_VAL r{}, r{}", dest, src)
            }
            Instruction::ConstructTyped {
                dest,
                src,
                type_info,
            } => write!(f, "CONSTRUCT_TYPED r{}, r{}, c{}", dest, src, type_info),
            Instruction::IsType {
                dest,
                value,
                type_path,
            } => write!(f, "IS_TYPE r{}, r{}, r{}", dest, value, type_path),
            Instruction::EnsureResult { dest, value } => {
                write!(f, "ENSURE_RESULT r{}, r{}", dest, value)
            }
            Instruction::MakeVec {
                dest,
                elements_start,
                count,
            } => write!(
                f,
                "MAKE_VEC r{}, r{}..{}",
                dest,
                elements_start,
                elements_start + *count as u32
            ),
            Instruction::MakeMap {
                dest,
                entries_start,
                count,
            } => write!(
                f,
                "MAKE_MAP r{}, r{}..{}",
                dest,
                entries_start,
                entries_start + 2 * *count as u32
            ),
            Instruction::VecPush { vec, value } => {
                write!(f, "VEC_PUSH r{}, r{}", vec, value)
            }
            Instruction::MakeVecWithSpread {
                dest,
                elements_start,
                count,
                spread_mask,
            } => write!(
                f,
                "MAKE_VEC_WITH_SPREAD r{}, r{}..{}, mask={:#x}",
                dest,
                elements_start,
                elements_start + *count as u32,
                spread_mask
            ),
            Instruction::SetElement {
                collection,
                index,
                value,
            } => write!(f, "SET_ELEMENT r{}, r{}, r{}", collection, index, value),
            Instruction::MergeMaps { dest, source } => {
                write!(f, "MERGE_MAPS r{}, r{}", dest, source)
            }
            Instruction::LoadVar { dest, var_name } => {
                write!(f, "LOAD_VAR r{}, c{}", dest, var_name)
            }
            Instruction::LoadVarOrDefault {
                dest,
                var_name,
                default_value,
            } => write!(
                f,
                "LOAD_VAR_OR_DEFAULT r{}, c{}, c{}",
                dest, var_name, default_value
            ),
            Instruction::StoreVar { var_name, value } => {
                write!(f, "STORE_VAR c{}, r{}", var_name, value)
            }
            Instruction::SetNamespace { namespace } => {
                write!(f, "SET_NAMESPACE c{}", namespace)
            }
            Instruction::LoadGlobal {
                dest,
                namespace,
                var_name,
            } => write!(f, "LOAD_GLOBAL r{}, c{}, c{}", dest, namespace, var_name),
            Instruction::StoreGlobal {
                namespace,
                var_name,
                value,
            } => write!(f, "STORE_GLOBAL c{}, c{}, r{}", namespace, var_name, value),
            Instruction::LoadScoped {
                dest,
                var_name,
                scope_depth,
            } => write!(
                f,
                "LOAD_SCOPED r{}, c{}, depth={}",
                dest, var_name, scope_depth
            ),
            Instruction::StoreScoped {
                var_name,
                value,
                scope_depth,
            } => write!(
                f,
                "STORE_SCOPED c{}, r{}, depth={}",
                var_name, value, scope_depth
            ),
            Instruction::DeferredVarExpr { var_name, thunk } => {
                write!(f, "DEFERRED_VAR_EXPR c{}, r{}", var_name, thunk)
            }
            Instruction::EnterScope { scope_type } => write!(f, "ENTER_SCOPE {}", scope_type),
            Instruction::ExitScope => write!(f, "EXIT_SCOPE"),
            Instruction::CaptureVar {
                dest,
                var_name,
                scope_depth,
            } => write!(
                f,
                "CAPTURE_VAR r{}, c{}, depth={}",
                dest, var_name, scope_depth
            ),
            Instruction::ReturnIfErr { src } => write!(f, "RETURN_IF_ERR r{}", src),
            Instruction::CheckConstraint {
                dest,
                src,
                spec,
                test,
            } => write!(
                f,
                "CHECK_CONSTRAINT r{} = r{} c{}{}",
                dest,
                src,
                spec,
                if *test { " test" } else { "" }
            ),
            Instruction::CheckParam {
                var_name,
                spec,
                mask,
                each,
            } => write!(
                f,
                "CHECK_PARAM c{} c{} mask={:#x}{}",
                var_name,
                spec,
                mask,
                if *each { " each" } else { "" }
            ),
            Instruction::ProvenArgs { function_id, mask } => {
                write!(f, "PROVEN_ARGS fn{} {:b}", function_id, mask)
            }
            Instruction::BeginErrorCapture => write!(f, "BEGIN_ERROR_CAPTURE"),
            Instruction::EndErrorCapture => write!(f, "END_ERROR_CAPTURE"),
            Instruction::WrapOk { dest, src } => write!(f, "WRAP_OK r{}, r{}", dest, src),
            Instruction::RegisterLocalImplementation {
                source_type,
                target_type,
                implementation_function_name,
            } => write!(
                f,
                "REGISTER_LOCAL_IMPLEMENTATION c{}, c{}, c{}",
                source_type, target_type, implementation_function_name
            ),
            Instruction::RegisterLocalType {
                type_name,
                constructor_function_name,
            } => write!(
                f,
                "REGISTER_LOCAL_TYPE c{}, c{}",
                type_name, constructor_function_name
            ),
        }
    }
}

impl BytecodeProgram {
    /// Create a new empty bytecode program
    pub fn new() -> Self {
        Self {
            constants: Vec::new(),
            functions: Vec::new(),
            lambdas: Vec::new(),
            global_names: Vec::new(),
            entry_point: Vec::new(),
            entry_register_count: 0,
            namespaces: NamespaceRegistry::new(),
            source_map: SourceMap::new(),
            constraint_types: Vec::new(),
            local_functions: AHashSet::new(),
            result_params: AHashMap::new(),
            direct_locals: AHashMap::new(),
            type_meta: AHashMap::new(),
            constant_index: AHashMap::new(),
            jit_shared: JitShareSlot::default(),
        }
    }

    /// Serialize the bytecode program to JSON
    pub fn serialize(&self) -> Result<Vec<u8>, String> {
        postcard::to_allocvec(self).map_err(|e| format!("Bytecode serialization failed: {}", e))
    }

    /// Deserialize the bytecode program from postcard bytes
    pub fn deserialize(data: &[u8]) -> Result<Self, String> {
        postcard::from_bytes(data).map_err(|e| format!("Bytecode deserialization failed: {}", e))
    }

    /// Hash a constant for the dedup index. Distinct-but-equal constants can
    /// hash apart (Val's cross-type equality), which only costs a duplicate
    /// pool entry; equal hashes are always verified with `==` before reuse.
    fn constant_hash(constant: &Constant) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hasher = ahash::AHasher::default();
        match constant {
            Constant::Val(v) => {
                0u8.hash(&mut hasher);
                // A boxed value hashes as its type name alone, which put
                // every lambda and thunk of a program in one bucket: each
                // new one was compared, instruction by instruction, with all
                // before it. A lambda hashes by its own contents here.
                match v {
                    crate::val::Val::Box(boxed) => {
                        match boxed.as_any().downcast_ref::<LambdaInfo>() {
                            Some(lambda) => lambda.hash(&mut hasher),
                            None => v.hash(&mut hasher),
                        }
                    }
                    _ => v.hash(&mut hasher),
                }
            }
            Constant::FunctionRef(s) => {
                1u8.hash(&mut hasher);
                s.hash(&mut hasher);
            }
            Constant::TypeRef(s) => {
                2u8.hash(&mut hasher);
                s.hash(&mut hasher);
            }
            Constant::VariantTypeRef(tr) => {
                3u8.hash(&mut hasher);
                tr.name.hash(&mut hasher);
            }
            Constant::StringRef(s) => {
                4u8.hash(&mut hasher);
                s.hash(&mut hasher);
            }
        }
        hasher.finish()
    }

    /// Rebuild the constant index from the pool (after deserialization or
    /// direct pushes to `constants`).
    fn rebuild_constant_index(&mut self) {
        self.constant_index.clear();
        for (i, c) in self.constants.iter().enumerate() {
            self.constant_index
                .entry(Self::constant_hash(c))
                .or_default()
                .push(i as ConstantId);
        }
    }

    /// Find an existing constant equal to `constant`, if any.
    fn find_constant(&mut self, constant: &Constant) -> Option<ConstantId> {
        if self.constant_index.is_empty() && !self.constants.is_empty() {
            self.rebuild_constant_index();
        }
        let hash = Self::constant_hash(constant);
        self.constant_index.get(&hash).and_then(|candidates| {
            candidates.iter().copied().find(|&id| {
                self.constants
                    .get(id as usize)
                    .is_some_and(|existing| Self::same_constant(existing, constant))
            })
        })
    }

    /// Whether two constants can share a pool slot: equal, and written the
    /// same way. Equality alone is numeric for a Dec and ignores a Map's key
    /// order, so `2.5` took the slot of an earlier `2.50` and printed as it.
    fn same_constant(a: &Constant, b: &Constant) -> bool {
        fn same_val(a: &crate::val::Val, b: &crate::val::Val) -> bool {
            use crate::val::Val;
            match (a, b) {
                (Val::Dec(x), Val::Dec(y)) => x == y && x.to_string() == y.to_string(),
                (Val::Vec(x), Val::Vec(y)) => {
                    x.len() == y.len() && x.iter().zip(y.iter()).all(|(x, y)| same_val(x, y))
                }
                (Val::Map(x), Val::Map(y)) => {
                    x.len() == y.len()
                        && x.iter()
                            .zip(y.iter())
                            .all(|((xk, xv), (yk, yv))| same_val(xk, yk) && same_val(xv, yv))
                }
                _ => a == b,
            }
        }
        match (a, b) {
            (Constant::Val(a), Constant::Val(b)) => a == b && same_val(a, b),
            _ => a == b,
        }
    }

    /// Add a constant to the pool, return its index
    pub fn add_constant(&mut self, constant: Constant) -> ConstantId {
        // Check if constant already exists to avoid duplicates
        if let Some(existing) = self.find_constant(&constant) {
            return existing;
        }

        let hash = Self::constant_hash(&constant);
        let id = self.constants.len() as ConstantId;
        self.constants.push(constant);
        self.constant_index.entry(hash).or_default().push(id);
        id
    }

    /// Add a Val as a constant, return its index
    pub fn add_val_constant(&mut self, val: crate::val::Val) -> ConstantId {
        self.add_constant(Constant::Val(val))
    }

    /// Add a function reference as a constant, return its index
    pub fn add_function_ref(&mut self, func_name: String) -> ConstantId {
        self.add_constant(Constant::FunctionRef(func_name.into()))
    }

    /// Add a type reference as a constant, return its index
    pub fn add_type_ref(&mut self, type_name: String) -> ConstantId {
        self.add_constant(Constant::TypeRef(type_name.into()))
    }

    /// Add a string reference as a constant, return its index
    pub fn add_string_ref(&mut self, s: String) -> ConstantId {
        self.add_constant(Constant::StringRef(s.into()))
    }

    /// Add a function to the program, return its index
    pub fn add_function(&mut self, function: FunctionInfo) -> FunctionId {
        let id = self.functions.len() as FunctionId;
        self.functions.push(function);
        id
    }

    /// Whether a call to `function_id` passes argument `index` as it is: the
    /// parameter is lazy or declared `Result`. A variadic function's last
    /// parameter covers every argument from its position on.
    pub fn keeps_param(&self, function_id: FunctionId, index: usize) -> bool {
        let Some(function) = self.functions.get(function_id as usize) else {
            return false;
        };
        let last = function.lazy_params.len().max(function.arity as usize);
        let index = if function.is_variadic && last > 0 {
            index.min(last - 1)
        } else {
            index
        };
        function.lazy_params.get(index).copied().unwrap_or(false)
            || self
                .result_params
                .get(&function_id)
                .and_then(|flags| flags.get(index))
                .copied()
                .unwrap_or(false)
    }

    /// The kind of the type `name` comes to through aliases of declared
    /// types: an alias of a record is a record.
    pub fn resolved_type_kind(&self, name: &str) -> Option<&TypeKind> {
        let mut kind = &self.type_meta.get(name)?.kind;
        for _ in 0..32 {
            match kind {
                TypeKind::Alias { target } => match self.type_meta.get(target.as_str()) {
                    Some(meta) => kind = &meta.kind,
                    None => return Some(kind),
                },
                _ => return Some(kind),
            }
        }
        None
    }

    /// How a runtime check reads a value tagged `name`. A tag of no type
    /// declared here is a variant by its `Enum.Variant` form, and otherwise
    /// `Unknown`, for the caller to read by shape.
    pub fn tag_class(&self, name: &str) -> TagClass {
        if name == "::hot::type/FunctionAlias" {
            return TagClass::Other;
        }
        match self.resolved_type_kind(name) {
            Some(TypeKind::Struct { .. }) => TagClass::Record,
            Some(TypeKind::Newtype { .. }) => TagClass::Newtype,
            Some(TypeKind::Variant { .. }) => TagClass::Variant,
            // A union's constructor tags record data with the union's name.
            Some(kind @ TypeKind::Union { .. }) => {
                if self.is_record_kind(kind, 0) {
                    TagClass::Record
                } else {
                    TagClass::Other
                }
            }
            Some(_) => TagClass::Other,
            None if crate::val::names_variant(name) => TagClass::Variant,
            None => TagClass::Unknown,
        }
    }

    /// Whether values of `kind` are records: a record type, or a union of
    /// them, a union member included (`ABC type AB | C`).
    fn is_record_kind(&self, kind: &TypeKind, depth: usize) -> bool {
        match kind {
            TypeKind::Struct { .. } => true,
            TypeKind::Union { members } if !members.is_empty() && depth < 16 => {
                members.iter().all(|member| {
                    self.resolved_type_kind(member)
                        .is_some_and(|kind| self.is_record_kind(kind, depth + 1))
                })
            }
            _ => false,
        }
    }

    /// Get the size in bytes of the bytecode program
    pub fn size_bytes(&self) -> usize {
        // Rough estimate - could be more precise
        std::mem::size_of::<Self>()
            + self.constants.len() * std::mem::size_of::<Constant>()
            + self.functions.len() * std::mem::size_of::<FunctionInfo>()
            + self.entry_point.len() * std::mem::size_of::<Instruction>()
    }

    /// Get the total number of instructions in the entry point (for REPL incremental execution)
    pub fn get_entry_instruction_count(&self) -> usize {
        self.entry_point.len()
    }

    /// Append instructions from another program (for cached bytecode + eval code)
    /// Returns the instruction index where the new instructions start
    pub fn append_instructions(&mut self, instructions: Vec<Instruction>) -> usize {
        let start_index = self.entry_point.len();
        self.entry_point.extend(instructions);
        start_index
    }

    /// Merge constants from another program and return a mapping of old IDs to new IDs
    pub fn merge_constants(&mut self, new_constants: Vec<Constant>) -> Vec<ConstantId> {
        let mut id_mapping = Vec::new();
        for constant in new_constants {
            // add_constant deduplicates via the constant index
            id_mapping.push(self.add_constant(constant));
        }
        id_mapping
    }

    /// Remap constant IDs in instructions based on a mapping
    pub fn remap_constant_ids(instructions: &mut [Instruction], id_mapping: &[ConstantId]) {
        for instruction in instructions.iter_mut() {
            match instruction {
                Instruction::LoadConst { constant, .. }
                    if (*constant as usize) < id_mapping.len() =>
                {
                    *constant = id_mapping[*constant as usize];
                }
                Instruction::LoadVar { var_name, .. }
                | Instruction::LoadVarOrDefault { var_name, .. }
                | Instruction::StoreVar { var_name, .. }
                | Instruction::SetNamespace {
                    namespace: var_name,
                }
                | Instruction::LoadGlobal { var_name, .. }
                | Instruction::StoreGlobal { var_name, .. }
                    if (*var_name as usize) < id_mapping.len() =>
                {
                    *var_name = id_mapping[*var_name as usize];
                }
                _ => {}
            }
        }
    }
}

impl Default for BytecodeProgram {
    fn default() -> Self {
        Self::new()
    }
}

/// Bytecode compilation statistics
#[derive(Debug, Clone, Default)]
pub struct CompilationStats {
    /// Number of instructions generated
    pub instruction_count: usize,
    /// Number of constants in pool
    pub constant_count: usize,
    /// Number of functions compiled
    pub function_count: usize,
    /// Compilation time in milliseconds
    pub compile_time_ms: u64,
    /// Memory usage in bytes
    pub memory_usage: usize,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn closure(
        family: Option<&Arc<Family>>,
        closure_env: AHashMap<String, crate::val::Val>,
    ) -> LambdaInfo {
        let mut lambda = LambdaInfo::from(LambdaParts {
            parameters: vec![],
            instructions: vec![],
            register_count: 0,
            moves: Vec::new(),
            capture_vars: closure_env.keys().cloned().collect(),
            closure_env,
            defining_namespace: "::t".to_string(),
            is_lazy_param: false,
            structural_hash_cache: Default::default(),
            defining_frame: None,
            result_params: Vec::new(),
            overloads: None,
        });
        lambda.family = family.cloned();
        lambda
    }

    fn family_of(value: &crate::val::Val) -> Option<Arc<Family>> {
        let crate::val::Val::Box(boxed) = value else {
            return None;
        };
        boxed.as_any().downcast_ref::<LambdaInfo>()?.family.clone()
    }

    fn held<'a>(value: &'a crate::val::Val, name: &str) -> &'a crate::val::Val {
        let crate::val::Val::Box(boxed) = value else {
            panic!("not a closure");
        };
        &boxed
            .as_any()
            .downcast_ref::<LambdaInfo>()
            .unwrap()
            .closure_env[name]
    }

    /// A member that captured closures of the record it is declared in (in
    /// a variable, in a Vec, inside another closure) doesn't keep the
    /// record alive, and reads back with the record in each of them.
    #[test]
    fn a_family_is_freed_when_a_member_holds_its_closures() {
        use crate::val::Val;
        let family = Family::new(None);
        let ahead = Val::Box(Box::new(closure(Some(&family), AHashMap::new())));
        let mut inner_env = AHashMap::new();
        inner_env.insert("cb".to_string(), ahead.clone());
        let wraps = Val::Box(Box::new(closure(None, inner_env)));
        let mut env = AHashMap::new();
        env.insert("cb".to_string(), ahead.clone());
        env.insert(
            "cbs".to_string(),
            Val::Vec(Arc::new(vec![Val::Int(1), ahead.clone()].into())),
        );
        env.insert("wraps".to_string(), wraps);
        env.insert("n".to_string(), Val::Int(7));
        family.declare("use@f", Val::Box(Box::new(closure(None, env))));
        drop(ahead);

        let (found, at) = family.find("use@f").expect("declared");
        assert!(Arc::ptr_eq(&at, &family));
        let FamilyMember::Declared(found) = found else {
            panic!("not declared");
        };
        let holds = |value: &Val| family_of(value).is_some_and(|own| Arc::ptr_eq(&own, &family));
        assert!(holds(held(&found, "cb")));
        assert!(holds(held(held(&found, "wraps"), "cb")));
        let Val::Vec(items) = held(&found, "cbs") else {
            panic!("not a Vec");
        };
        assert!(holds(&items[1]));
        assert_eq!(held(&found, "n"), &Val::Int(7));

        let alive = Arc::downgrade(&family);
        drop((found, at, family));
        assert!(alive.upgrade().is_none(), "the record outlived its holders");
    }

    /// A closure in a collection too long to look into keeps its record. One
    /// the member captured next to such a collection doesn't keep the record
    /// alive.
    #[test]
    fn a_long_collection_of_a_family_member_is_not_looked_into() {
        use crate::val::Val;
        let family = Family::new(None);
        let ahead = Val::Box(Box::new(closure(Some(&family), AHashMap::new())));
        let mut items = vec![Val::Int(0); Family::HELD_VALUES + 8];
        items.push(ahead.clone());
        let mut env = AHashMap::new();
        env.insert("xs".to_string(), Val::Vec(Arc::new(items.into())));
        family.declare("use@f", Val::Box(Box::new(closure(None, env))));
        let Some((FamilyMember::Declared(found), _)) = family.find("use@f") else {
            panic!("not declared");
        };
        let Val::Vec(items) = held(&found, "xs") else {
            panic!("not a Vec");
        };
        let own = family_of(items.last().unwrap()).expect("a record");
        assert!(Arc::ptr_eq(&own, &family));
        drop(found);

        let family = Family::new(None);
        let ahead = Val::Box(Box::new(closure(Some(&family), AHashMap::new())));
        let rows = vec![Val::Int(0); Family::LOOKED_AT + 8];
        let mut env = AHashMap::new();
        env.insert("rows".to_string(), Val::Vec(Arc::new(rows.into())));
        env.insert("cb".to_string(), ahead);
        family.declare("use@f", Val::Box(Box::new(closure(None, env))));
        let Some((FamilyMember::Declared(found), _)) = family.find("use@f") else {
            panic!("not declared");
        };
        let own = family_of(held(&found, "cb")).expect("a record");
        assert!(Arc::ptr_eq(&own, &family));
        let alive = Arc::downgrade(&family);
        drop((found, own, family));
        assert!(alive.upgrade().is_none(), "the record outlived its holders");
    }

    /// A member with more values in short collections than are looked at
    /// is stored as it is: what it holds still has its record.
    #[test]
    fn a_large_family_member_is_stored_whole() {
        use crate::val::Val;
        let family = Family::new(None);
        let ahead = Val::Box(Box::new(closure(Some(&family), AHashMap::new())));
        let short = Val::Vec(Arc::new(vec![Val::Int(0); Family::HELD_VALUES].into()));
        let mut env = AHashMap::new();
        for index in 0..5 {
            env.insert(format!("xs{index}"), short.clone());
        }
        env.insert("cb".to_string(), ahead);
        family.declare("use@f", Val::Box(Box::new(closure(None, env))));
        let stored = family.members.lock()[0].relinked;
        assert!(!stored);
        let Some((FamilyMember::Declared(found), _)) = family.find("use@f") else {
            panic!("not declared");
        };
        let own = family_of(held(&found, "cb")).expect("a record");
        assert!(Arc::ptr_eq(&own, &family));
    }

    /// A member that holds a closure a call below returned, whose own
    /// record is under the member's, doesn't keep either alive; nor does a
    /// member down there that holds a closure of the record above. Each
    /// reads back with its records in place.
    #[test]
    fn a_family_is_freed_when_a_member_holds_a_closure_of_a_record_below() {
        use crate::val::Val;
        let family = Family::new(None);
        let below = Family::new(Some(Arc::clone(&family)));
        let ahead = Val::Box(Box::new(closure(Some(&family), AHashMap::new())));
        let mut env = AHashMap::new();
        env.insert("cb".to_string(), ahead.clone());
        below.declare("ib@g", Val::Box(Box::new(closure(None, env))));
        let returned = Val::Box(Box::new(closure(Some(&below), AHashMap::new())));
        let mut env = AHashMap::new();
        env.insert("h".to_string(), returned.clone());
        env.insert("cb".to_string(), ahead.clone());
        family.declare("use@f", Val::Box(Box::new(closure(None, env))));
        drop((ahead, returned));

        let Some((FamilyMember::Declared(found), _)) = family.find("use@f") else {
            panic!("not declared");
        };
        let own = family_of(held(&found, "cb")).expect("a record");
        assert!(Arc::ptr_eq(&own, &family));
        let copy = family_of(held(&found, "h")).expect("a record");
        assert!(copy.same(&below));
        assert!(Arc::ptr_eq(copy.parent().expect("a parent"), &family));
        let Some((FamilyMember::Declared(inner), at)) = copy.find("ib@g") else {
            panic!("not declared");
        };
        assert!(Arc::ptr_eq(&at, &copy));
        let above = family_of(held(&inner, "cb")).expect("a record");
        assert!(Arc::ptr_eq(&above, &family));

        let alive = (Arc::downgrade(&family), Arc::downgrade(&below.members));
        drop((found, own, copy, inner, at, above, below, family));
        assert!(
            alive.0.upgrade().is_none(),
            "the record outlived its holders"
        );
        assert!(
            alive.1.upgrade().is_none(),
            "the record below outlived its holders"
        );
    }

    /// A union whose members are unions of records is a union of records:
    /// a value tagged with its name is a structural Map.
    #[test]
    fn a_union_of_record_unions_tags_records() {
        let mut program = BytecodeProgram::new();
        let meta = |kind| TypeMeta {
            kind,
            refined: false,
            open: false,
        };
        for name in ["::t/A", "::t/B", "::t/C"] {
            program
                .type_meta
                .insert(name.to_string(), meta(TypeKind::Struct { info: None }));
        }
        program.type_meta.insert(
            "::t/N".to_string(),
            meta(TypeKind::Newtype {
                base: "Int".to_string(),
            }),
        );
        let union = |members: &[&str]| TypeKind::Union {
            members: members.iter().map(|m| m.to_string()).collect(),
        };
        program
            .type_meta
            .insert("::t/AB".to_string(), meta(union(&["::t/A", "::t/B"])));
        program
            .type_meta
            .insert("::t/ABC".to_string(), meta(union(&["::t/AB", "::t/C"])));
        program
            .type_meta
            .insert("::t/ABN".to_string(), meta(union(&["::t/AB", "::t/N"])));
        program
            .type_meta
            .insert("::t/Loop".to_string(), meta(union(&["::t/Loop"])));
        assert_eq!(program.tag_class("::t/AB"), TagClass::Record);
        assert_eq!(program.tag_class("::t/ABC"), TagClass::Record);
        assert_eq!(program.tag_class("::t/ABN"), TagClass::Other);
        assert_eq!(program.tag_class("::t/Loop"), TagClass::Other);
    }

    #[test]
    fn test_bytecode_program_creation() {
        let mut program = BytecodeProgram::new();

        // Add some constants
        let str_const = program.add_constant(Constant::Val(crate::val::Val::from("hello")));
        let int_const = program.add_constant(Constant::Val(crate::val::Val::Int(42)));

        assert_eq!(str_const, 0);
        assert_eq!(int_const, 1);
        assert_eq!(program.constants.len(), 2);
    }

    #[test]
    fn test_constant_deduplication() {
        let mut program = BytecodeProgram::new();

        // Add the same constant twice
        let id1 = program.add_constant(Constant::Val(crate::val::Val::Int(42)));
        let id2 = program.add_constant(Constant::Val(crate::val::Val::Int(42)));

        // Should return the same ID
        assert_eq!(id1, id2);
        assert_eq!(program.constants.len(), 1);
    }

    #[test]
    fn test_instruction_display() {
        let inst = Instruction::LoadConst {
            dest: 0,
            constant: 5,
        };
        assert_eq!(format!("{}", inst), "LOAD_CONST r0, c5");

        let inst = Instruction::Add {
            dest: 2,
            left: 0,
            right: 1,
        };
        assert_eq!(format!("{}", inst), "ADD r2, r0, r1");

        let inst = Instruction::LoadVarOrDefault {
            dest: 1,
            var_name: 2,
            default_value: 3,
        };
        assert_eq!(format!("{}", inst), "LOAD_VAR_OR_DEFAULT r1, c2, c3");
        assert!(!format!("{}", inst).contains("LoadVarOrDefault"));

        let inst = Instruction::BeginErrorCapture;
        assert_eq!(format!("{}", inst), "BEGIN_ERROR_CAPTURE");
    }
}
