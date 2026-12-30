// Virtual machine for Hot bytecode.

use crate::lang::bytecode::{
    BytecodeProgram, Constant, ConstantId, FlowResultModifier, FlowType, FunctionId, Instruction,
    RegisterId, ScopeType,
};
use crate::lang::compiler::core_registry::CoreVariableRegistry;
use crate::lang::emitter::{CallCap, CallCounter};
use crate::lang::moves::flag;
use crate::lang::runtime::error::RuntimeError;
use crate::lang::runtime::jit::{
    CallNames, CallTracing, CodeMemoryStatus, JitConfig, JitFunctionProfile, JitRuntimeState,
    ParamArrows,
};
use crate::lang::runtime::native_core::NativeCoreShadows;
use crate::val::Val;
use crate::val::ValIndexMap;
use ahash::{AHashMap, AHashSet};
use indexmap::IndexMap;
use std::sync::Arc;
use std::sync::RwLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use uuid::Uuid;

mod built;
mod constraints;
mod library;
pub(crate) mod native_wrapper;
pub(crate) use constraints::ParamCheck;

/// Default maximum Hot-level recursion depth. Each user-visible function call
/// adds one to the depth counter (dispatch wrappers like `call`/`call-lib` are
/// not counted). Hitting this limit returns a structured runtime error
/// instead of letting the OS stack overflow take down the process.
///
/// The host runs with a 64 MB Tokio thread stack, and a typical VM frame is on
/// the order of tens of KB, so 4096 is well within the stack budget while
/// still admitting the natural-recursion patterns user code tends to write
/// (tree walks, JSON traversal, parser combinators, etc.).
///
/// Override at runtime with `HOT_MAX_RECURSION_DEPTH=<n>`.
pub const DEFAULT_MAX_RECURSION_DEPTH: usize = 4096;

/// Strip the compiler's per-cond uniqueness suffix from a branch name so it can
/// be exposed as a user-visible map key (for `cond-all|map`, `match-all|map`,
/// etc.). The compiler appends `\0c<digits>` to every cond/match branch name
/// to avoid `ConstantId` collisions across nested or sibling flows; the NUL
/// byte cannot appear in a user-supplied label, so finding it is unambiguous.
pub(crate) fn user_facing_branch_name(internal: &str) -> &str {
    match internal.find('\0') {
        Some(idx) => &internal[..idx],
        None => internal,
    }
}

/// The `All<Map>` key of a pipe's stage: `pipe_0` is the initial value and
/// `pipe_1` the first call's result, as unnamed `cond-all` branches are
/// `cond_branch_0`, `cond_branch_1`, ... A `$` key would read as a type tag
/// and be hidden when the map is shown.
pub(crate) fn pipe_step_key(index: usize) -> String {
    format!("pipe_{index}")
}

/// The core function an unqualified call to `name` reaches, as
/// `core_functions` registers it. A qualified name wins over a bare one, and
/// when several namespaces declare the same core name, the last one
/// registered wins, as the core variable registry does, so `resolve("trim")`,
/// parallel-flow captures and compiled code pick the same function as a
/// direct call.
pub(crate) fn core_function_name<'a>(
    core_functions: &'a IndexMap<String, crate::lang::bytecode::FunctionId>,
    name: &str,
) -> Option<&'a str> {
    let suffix = format!("/{name}");
    let mut unqualified_match = None;
    for registered_name in core_functions.keys().rev() {
        if registered_name.contains('/') && registered_name.ends_with(&suffix) {
            return Some(registered_name);
        }
        if registered_name == name && unqualified_match.is_none() {
            unqualified_match = Some(registered_name.as_str());
        }
    }
    unqualified_match
}

/// Remember what a lookup by `name` found. A program can look up names it
/// makes, so the memo stops growing at a size no program's own names reach.
fn memoize<T>(memo: &std::cell::RefCell<AHashMap<String, T>>, name: &str, found: T) {
    const MAX_NAMES: usize = 1 << 14;
    let mut memo = memo.borrow_mut();
    if memo.len() < MAX_NAMES {
        memo.insert(name.to_string(), found);
    }
}

/// `dest` with the entries of the map spread `{...source}` merged in, as
/// `MergeMaps` makes it: a constructed value contributes its fields. Compiled
/// code merges with it too.
pub(crate) fn merge_map_spread(dest: Val, source: &Val) -> VmResult<Val> {
    match (dest, crate::val::map_spread_entries(source)) {
        (Val::Map(mut dest_map), Some(entries)) => {
            check_spread_size(dest_map.len(), entries.len())?;
            let dest = crate::val::make_mut(&mut dest_map);
            for (k, v) in entries.iter() {
                dest.insert(k.clone(), v.clone());
            }
            Ok(Val::Map(dest_map))
        }
        (dest, entries) => {
            let message = match source {
                Val::Map(m) if entries.is_none() && crate::val::is_tagged_wrapper(m) => {
                    format!(
                        "Cannot spread a {} value into a map: it has no fields",
                        crate::val::tagged_type_name(m).unwrap_or("typed")
                    )
                }
                _ => format!(
                    "MergeMaps requires two maps, got: {:?} and {:?}",
                    dest, source
                ),
            };
            Err(VmError::runtime(message))
        }
    }
}

/// [`merge_map_spread`] on a `source` the caller owns. A spread into a map
/// with no entries yet (`{...source, key: value}`) is the source's own
/// entries, so the result takes the source's storage instead of copying each
/// entry; a later write to it copies only if something else still holds it.
pub(crate) fn merge_map_spread_owned(dest: Val, source: Val) -> VmResult<Val> {
    if matches!(&dest, Val::Map(entries) if entries.is_empty())
        && crate::val::map_spread_entries(&source).is_some()
    {
        return Ok(spread_entries_owned(source));
    }
    merge_map_spread(dest, &source)
}

/// The map of entries `{...source}` contributes, by value: `source` itself,
/// or a constructed value's fields.
fn spread_entries_owned(source: Val) -> Val {
    if source.is_err() {
        return source;
    }
    crate::val::into_fields(source)
}

/// Whether a literal holding `held` elements may take `more` by a spread. A
/// literal's own elements are as many as were written; what a spread adds is
/// up to the program, and `[...v, ...v]` doubles.
pub(crate) fn check_spread_size(held: usize, more: usize) -> VmResult<()> {
    crate::lang::runtime::limits::check_collection_size("spread", held.saturating_add(more))
        .map_err(|error| VmError::runtime(error.to_string()))
}

/// `target` with `value` appended, as `items[] value` makes it: a Null
/// target starts a vector. Compiled code appends with it too.
pub(crate) fn append_to_vec(target: Val, value: Val) -> VmResult<Val> {
    match target {
        Val::Vec(mut elements) => {
            crate::lang::runtime::limits::check_collection_size("append", elements.len() + 1)
                .map_err(|error| VmError::runtime(error.to_string()))?;
            crate::val::make_mut(&mut elements).push(value);
            Ok(Val::Vec(elements))
        }
        Val::Null => Ok(Val::vec(vec![value])),
        other => Err(VmError::runtime(format!(
            "Cannot append to {:?}, expected a vector",
            other
        ))),
    }
}

/// Whether `instruction` is a step of a deep assignment (`m.items[] x`): it
/// takes a part out of a value to write it, or puts one in.
fn writes_part(instruction: &Instruction) -> bool {
    matches!(
        instruction,
        Instruction::DotAccess { .. }
            | Instruction::DotAccessOrDefault { .. }
            | Instruction::DynamicDotAccess { .. }
            | Instruction::DotSet { .. }
            | Instruction::DynamicDotSet { .. }
            | Instruction::VecAppend { .. }
    )
}

fn is_terminal_payload(val: &Val) -> bool {
    terminal_payload_type(val).is_some()
}

fn is_cancellation_payload(val: &Val) -> bool {
    matches!(
        terminal_payload_type(val).as_deref(),
        Some("::hot::run/Cancellation" | "::hot::task/Cancellation")
    )
}

fn terminal_payload_type(val: &Val) -> Option<String> {
    if let Val::Map(map) = val
        && let Some(type_str) = crate::val::tagged_type_name(map)
        && matches!(
            type_str,
            "::hot::run/Failure"
                | "::hot::task/Failure"
                | "::hot::run/Cancellation"
                | "::hot::task/Cancellation"
        )
    {
        return Some(type_str.to_owned());
    }

    None
}

/// Resolve the active recursion-depth cap, honoring `HOT_MAX_RECURSION_DEPTH`.
/// Cached after first read so we don't re-parse the env on every call.
pub fn max_recursion_depth() -> usize {
    use std::sync::OnceLock;
    static CACHED: OnceLock<usize> = OnceLock::new();
    *CACHED.get_or_init(|| {
        std::env::var("HOT_MAX_RECURSION_DEPTH")
            .ok()
            .and_then(|s| s.parse::<usize>().ok())
            .filter(|n| *n > 0)
            .unwrap_or(DEFAULT_MAX_RECURSION_DEPTH)
    })
}

/// How many `parallel` flows may be open inside one another before the next
/// is refused. Each branch of a `parallel` flow runs on a thread of its own,
/// so a function that reaches itself through one opens a level of threads
/// per call: far costlier than a frame, and outside the recursion limit,
/// which each branch's VM counted from zero. Real nesting (a divide-and-
/// conquer over a tree) is logarithmic in its input.
///
/// Override at runtime with `HOT_MAX_PARALLEL_DEPTH=<n>`.
pub const DEFAULT_MAX_PARALLEL_DEPTH: usize = 64;

/// Resolve the active cap on nested `parallel` flows, honoring
/// `HOT_MAX_PARALLEL_DEPTH`. Cached after first read.
pub fn max_parallel_depth() -> usize {
    use std::sync::OnceLock;
    static CACHED: OnceLock<usize> = OnceLock::new();
    *CACHED.get_or_init(|| {
        std::env::var("HOT_MAX_PARALLEL_DEPTH")
            .ok()
            .and_then(|s| s.parse::<usize>().ok())
            .filter(|n| *n > 0)
            .unwrap_or(DEFAULT_MAX_PARALLEL_DEPTH)
    })
}

/// Whether `value` is a typed value's failed update: an Err holding a
/// `ConstraintError` of an update. A deep-path set (`m.i.n -1`) writes each
/// part it updated back into the value holding it (`Instruction::DotSet`'s
/// `back`), so a part whose update failed reaches its holder as this error,
/// and the holder becomes it, as a typed value whose own update fails does,
/// and the enclosing code goes on. An ordinary write stores the error as it
/// stores any value (`state.last-err e`).
pub(crate) fn is_failed_update(value: &Val) -> bool {
    if !value.is_err() {
        return false;
    }
    let Some(Val::Map(cause)) = value.unwrap_err() else {
        return false;
    };
    crate::val::tagged_type_name(cause)
        .is_some_and(|name| name.starts_with("::hot::type/ConstraintError."))
        && matches!(
            cause.get(&Val::from("$val")),
            Some(Val::Map(payload))
                if matches!(payload.get(&Val::from("boundary")), Some(Val::Str(b)) if &**b == "update")
        )
}

/// The error for a call refused at `depth` because it would pass `max`
/// (see [`max_recursion_depth`]).
pub(crate) fn recursion_limit_message(depth: usize, max: usize) -> String {
    format!(
        "Function call recursion limit reached (depth {}, max {}). \
         This usually indicates unbounded recursion. \
         Use tail recursion (TCO-eligible position), an iterative form, \
         or raise HOT_MAX_RECURSION_DEPTH if your workload genuinely needs deeper calls.",
        depth, max,
    )
}

/// Failure state that can be shared across threads for parallel execution
#[derive(Debug, Clone)]
pub struct FailureState {
    pub msg: String,
    pub data: Val,
    /// True when the halt records a plain `VmError` raised inside a JIT'd
    /// frame (not a Result.Err consumption). The JIT boundary surfaces these
    /// with the message as-is; Result halts get the interpreter's
    /// `Result error:` prefix. The interpreter never records plain runtime
    /// errors here (they unwind natively), so this is always false outside
    /// the JIT helper path.
    pub plain_vm_error: bool,
    /// True when the halt is a consumed `Result.Err` (an Err used where a
    /// value is needed), as opposed to `fail()` or a runtime error.
    pub consumed: bool,
}

impl FailureState {
    /// The halt's message as a run reports it: a consumed Err reads
    /// `Result error: <message>`; any other halt, its message alone.
    pub fn halt_message(&self) -> String {
        if self.consumed {
            format!("Result error: {}", self.msg)
        } else {
            self.msg.clone()
        }
    }
}

/// A local function's name as a scope holds it, and its one signature for
/// an argument count when it has no other (see `Vm::local_dispatch`).
type LocalDispatch = (Arc<str>, Option<(FunctionId, usize)>);

/// A halt a VM recorded: its failure, or its cancellation. `is_recorded` says
/// that `halt` holds one, so both change under `halt`'s lock.
#[derive(Debug)]
pub struct VmHaltState<T> {
    is_recorded: AtomicBool,
    halt: RwLock<Option<T>>,
    /// For a branch of a `parallel` flow, the state of the VM that runs the
    /// flow. A halt there is the branch's too, but not the branch's to clear.
    flow: Option<Arc<VmHaltState<T>>>,
}

pub type VmFailureState = VmHaltState<FailureState>;
pub type VmCancellationState = VmHaltState<CancellationState>;

impl<T> Default for VmHaltState<T> {
    fn default() -> Self {
        Self {
            is_recorded: AtomicBool::new(false),
            halt: RwLock::new(None),
            flow: None,
        }
    }
}

impl<T: Clone> VmHaltState<T> {
    /// The state of one branch of a flow that a VM with the state `flow` runs.
    fn of_branch(flow: &Arc<Self>) -> Arc<Self> {
        Arc::new(Self {
            flow: Some(Arc::clone(flow)),
            ..Self::default()
        })
    }

    /// Record `halt`, and return true, unless one is recorded: the first one
    /// wins.
    pub(crate) fn set(&self, halt: T) -> bool {
        let mut recorded = self.halt.write().unwrap_or_else(|e| e.into_inner());
        if recorded.is_some() {
            return false;
        }
        *recorded = Some(halt);
        self.is_recorded.store(true, Ordering::Release);
        true
    }

    /// Clear this state's own halt, and no flow's.
    pub(crate) fn reset(&self) {
        let mut recorded = self.halt.write().unwrap_or_else(|e| e.into_inner());
        self.is_recorded.store(false, Ordering::Release);
        *recorded = None;
    }

    /// Whether this VM has halted so, or a flow it runs a branch of.
    #[inline]
    pub(crate) fn is_set(&self) -> bool {
        let mut state = self;
        loop {
            if state.is_recorded.load(Ordering::Acquire) {
                return true;
            }
            match &state.flow {
                Some(flow) => state = flow,
                None => return false,
            }
        }
    }

    /// Whether a flow this VM runs a branch of has halted so.
    fn is_set_by_flow(&self) -> bool {
        self.flow.as_ref().is_some_and(|flow| flow.is_set())
    }

    /// The halt [`Self::is_set`] tells of, this state's own first.
    pub(crate) fn get(&self) -> Option<T> {
        let mut state = self;
        loop {
            if let Some(halt) = state.own() {
                return Some(halt);
            }
            state = state.flow.as_deref()?;
        }
    }

    fn own(&self) -> Option<T> {
        if !self.is_recorded.load(Ordering::Acquire) {
            return None;
        }
        self.halt.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Make the halt a branch ended with its flow's.
    fn publish(&self) {
        if let (Some(flow), Some(halt)) = (&self.flow, self.own()) {
            flow.set(halt);
        }
    }
}

/// Cancellation state that can be shared across threads for parallel execution
#[derive(Debug, Clone)]
pub struct CancellationState {
    pub msg: String,
    pub data: Val,
}

/// What a worker VM changed in the run's context (`::hot::ctx`) after it was
/// forked: the values it set, the keys it marked secret, and the defaults it
/// filled in. See [`VirtualMachine::context_changes_since`].
#[derive(Default)]
pub(crate) struct VmContextChanges {
    values: Vec<(String, Val)>,
    secret_keys: Vec<String>,
    default_hashes: Vec<u64>,
}

#[derive(Clone)]
pub(crate) struct VmHostContext {
    emitter: Option<Arc<dyn crate::lang::emitter::EngineEventEmitter>>,
    execution_context: Option<crate::lang::event::ExecutionContext>,
    database_pool: Option<Arc<crate::db::DatabasePool>>,
    file_storage: Option<Arc<dyn crate::file_storage::FileStorage>>,
    store: Option<Arc<dyn crate::store::Store>>,
    embedding_provider: Option<Arc<dyn crate::store::embedding::EmbeddingProvider>>,
    event_publisher: Option<Arc<dyn crate::lang::event::EventPublisher>>,
    stream_publisher: Option<Arc<crate::stream::StreamPubSub>>,
    task_queue: Option<Arc<crate::queue::ProcessingQueue<crate::lang::hot::task::TaskRequest>>>,
    task_receiver: Option<Arc<parking_lot::Mutex<tokio::sync::mpsc::Receiver<Val>>>>,
    external_cancel: Option<Arc<AtomicBool>>,
    run_capture: Arc<crate::lang::hot::io::RunCapture>,
    task_id: Option<uuid::Uuid>,
    context_storage: AHashMap<String, Val>,
    secret_keys: AHashSet<String>,
    ctx_default_hashes: AHashSet<u64>,
    run_start_time: chrono::DateTime<chrono::Utc>,
    run_start_instant: std::time::Instant,
    native_core_shadows: Arc<NativeCoreShadows>,
    sorted_key_indices: Option<Arc<Vec<usize>>>,
    meta_calls_read: Arc<AtomicBool>,
    run_row_memo: Arc<crate::db::run::RunRowMemo>,
    zip_directories: Arc<crate::lang::hot::zip::Directories>,
}

/// Virtual machine execution error
#[derive(Debug, Clone)]
pub enum VmError {
    InvalidRegister(RegisterId),
    InvalidConstant(ConstantId),
    RuntimeError(RuntimeError),
}

impl std::fmt::Display for VmError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            VmError::InvalidRegister(reg) => write!(f, "Invalid register: r{}", reg),
            VmError::InvalidConstant(const_id) => write!(f, "Invalid constant: c{}", const_id),
            VmError::RuntimeError(runtime_error) => write!(f, "{}", runtime_error),
        }
    }
}

pub type VmResult<T> = Result<T, VmError>;

/// Marks a run admission that must stay pending. The engine places it at the
/// start of the error only for its own admission step, which runs before any
/// user code; user errors are always wrapped, so their text cannot spoof it.
pub const RUN_ADMISSION_DEFERRED: &str = "[run-admission]";

/// The engine's error text for a failed admission step.
pub fn admission_failure(error: VmError) -> String {
    let message = error.to_string();
    if message.contains(RUN_ADMISSION_DEFERRED) {
        format!("{RUN_ADMISSION_DEFERRED} {message}")
    } else {
        message
    }
}

/// Result of executing function instructions.
/// Can either be a final value or a tail call request.
#[derive(Debug, Clone)]
enum FunctionExecutionResult {
    /// Function returned a value
    Value(Val),
    /// Function wants to perform a tail call - restart with new arguments
    TailCall {
        /// The function ID being tail-called (must match current function)
        function_id: FunctionId,
        /// New argument values to use
        args: Vec<Val>,
    },
}

impl VmError {
    /// Create a runtime error from a string message
    pub fn runtime(message: String) -> Self {
        VmError::RuntimeError(RuntimeError::new(message))
    }

    /// Create a runtime error from a string message with instruction pointer context
    pub fn runtime_with_ip(message: String, ip: usize) -> Self {
        VmError::RuntimeError(RuntimeError::new(message).with_instruction_pointer(ip))
    }
}

/// The callee of a call, for preparing its arguments
/// (`VirtualMachine::prepare_call_args`).
#[derive(Clone, Copy)]
pub(crate) enum CallTarget<'a> {
    /// A compiled user function.
    Function(FunctionId),
    /// A lambda.
    Lambda(&'a crate::lang::bytecode::LambdaInfo),
    /// A function value (name, reference, lambda or typed `Fn`), resolved
    /// the way the call dispatches it.
    Value(&'a Val),
    /// A native, by name.
    Native(&'a str),
}

/// A call's arguments: lent by a caller that keeps them, or given up by one
/// that doesn't. A callee binds a given argument by moving it, so the
/// binding is the only holder of a value its caller has no other use for.
/// The compiled code a loop's callback ran by on an earlier call, which the
/// loop keeps (`PreparedFunction::CallableVal`) for its later calls: they
/// skip the lookup, which hashes the lambda's code, and go straight to the
/// code when their arguments fit it.
pub(crate) struct CompiledLambdaEntry {
    compiled: Arc<crate::lang::runtime::jit::JitCompiledFunction>,
    captures: Vec<Val>,
}

/// Where a loop keeps its callback's [`CompiledLambdaEntry`].
pub(crate) type LambdaCallCache = std::cell::RefCell<Option<CompiledLambdaEntry>>;

pub(crate) enum CallArgs<'a> {
    Lent(&'a [Val]),
    Given(Vec<Val>),
}

impl<'a> From<&'a [Val]> for CallArgs<'a> {
    fn from(args: &'a [Val]) -> Self {
        CallArgs::Lent(args)
    }
}

impl<'a> From<&'a Vec<Val>> for CallArgs<'a> {
    fn from(args: &'a Vec<Val>) -> Self {
        CallArgs::Lent(args)
    }
}

impl From<Vec<Val>> for CallArgs<'_> {
    fn from(args: Vec<Val>) -> Self {
        CallArgs::Given(args)
    }
}

impl CallArgs<'_> {
    /// The arguments, to read. A bound argument reads as Null afterwards.
    pub(crate) fn as_slice(&self) -> &[Val] {
        match self {
            CallArgs::Lent(args) => args,
            CallArgs::Given(args) => args,
        }
    }

    /// Argument `index` for the callee to keep, Null when there is none:
    /// moved out of given arguments, copied from lent ones.
    fn bind(&mut self, index: usize) -> Val {
        match self {
            CallArgs::Lent(args) => args.get(index).cloned().unwrap_or(Val::Null),
            CallArgs::Given(args) => args
                .get_mut(index)
                .map(|arg| std::mem::replace(arg, Val::Null))
                .unwrap_or(Val::Null),
        }
    }

    /// The arguments from `index` on, for a variadic parameter to keep.
    fn bind_rest(&mut self, index: usize) -> Vec<Val> {
        match self {
            CallArgs::Lent(args) => args.get(index..).unwrap_or_default().to_vec(),
            CallArgs::Given(args) if index < args.len() => args.drain(index..).collect(),
            CallArgs::Given(_) => Vec::new(),
        }
    }
}

/// What a register holds once an instruction has moved its value out: the
/// plan (`lang::moves`) found no later read of it. A debug build leaves a
/// marker that fails any read, so a plan that is wrong about a register
/// fails a test instead of handing Null to whatever read it.
#[cfg(debug_assertions)]
#[derive(Debug, Clone)]
struct MovedOut;

#[cfg(debug_assertions)]
impl crate::val::ValBox for MovedOut {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
    fn into_any(self: Box<Self>) -> Box<dyn std::any::Any> {
        self
    }
    fn clone_box(&self) -> Box<dyn crate::val::ValBox> {
        Box::new(MovedOut)
    }
    fn equals(&self, other: &dyn crate::val::ValBox) -> bool {
        other.as_any().is::<MovedOut>()
    }
    fn hash(&self, _state: &mut dyn std::hash::Hasher) {}
    fn to_string(&self) -> String {
        "<moved>".to_string()
    }
    fn compare(&self, _other: &dyn crate::val::ValBox) -> Option<std::cmp::Ordering> {
        None
    }
    fn serialize_json(&self) -> Result<serde_json::Value, String> {
        Err("a moved register has no value".to_string())
    }
    fn type_name(&self) -> &'static str {
        "MovedOut"
    }
}

/// What a binding holds once a `LoadVar` has taken its value (see
/// `VirtualMachine::take_variable`). The binding stays in its scope, so the
/// name still shadows what it shadowed, and a read of it is an error: the
/// plan found no later read, so one means the plan was wrong, and failing
/// is better than handing on Null or an outer variable of the same name.
#[derive(Debug, Clone)]
struct MovedBinding;

impl crate::val::ValBox for MovedBinding {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
    fn into_any(self: Box<Self>) -> Box<dyn std::any::Any> {
        self
    }
    fn clone_box(&self) -> Box<dyn crate::val::ValBox> {
        Box::new(MovedBinding)
    }
    fn equals(&self, other: &dyn crate::val::ValBox) -> bool {
        other.as_any().is::<MovedBinding>()
    }
    fn hash(&self, _state: &mut dyn std::hash::Hasher) {}
    fn to_string(&self) -> String {
        "<moved>".to_string()
    }
    fn compare(&self, _other: &dyn crate::val::ValBox) -> Option<std::cmp::Ordering> {
        None
    }
    fn serialize_json(&self) -> Result<serde_json::Value, String> {
        Err("a moved binding has no value".to_string())
    }
    fn type_name(&self) -> &'static str {
        "MovedBinding"
    }
}

/// Whether a binding's value was taken out of it.
fn is_moved_binding(value: &Val) -> bool {
    matches!(value, Val::Box(boxed) if boxed.as_any().is::<MovedBinding>())
}

/// Whether `holed` (see `LexicalScope::holed`) has the variable at `position`.
fn is_holed(holed: u64, position: usize) -> bool {
    holed != 0 && position < 64 && holed & (1 << position) != 0
}

/// Whether taking `value` out of its binding is worth it and safe: a Vec,
/// a Map or a long Str is what a writer copies while it is shared. A callable
/// value stays, since a call through its name looks the binding up when it
/// runs; a Str that names a function is short.
fn is_takeable(value: &Val) -> bool {
    match value {
        Val::Vec(_) => true,
        Val::Str(text) => text.is_long(),
        Val::Map(map) => !matches!(
            crate::val::tagged_type_name(map),
            Some("::hot::type/Fn" | "::hot::type/FunctionAlias")
        ),
        _ => false,
    }
}

#[cfg(debug_assertions)]
fn moved_out() -> Val {
    Val::Box(Box::new(MovedOut))
}

#[cfg(not(debug_assertions))]
#[inline(always)]
fn moved_out() -> Val {
    Val::Null
}

/// Source of `LexicalScope::frame_id`.
static NEXT_FRAME_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// A map keyed by names from the program (variables, local types): aHash
/// with fixed keys, which costs nothing to set up. A frame builds three of
/// these per call, and std's hasher read a thread-local seed for each.
/// The keys come from the program's own source, not from outside input.
pub(crate) type NameMap<K, V> = IndexMap<K, V, std::hash::BuildHasherDefault<ahash::AHasher>>;

/// What a compiled call binds, kept as the call has it. Its code keeps its
/// locals in registers, so most such calls end without a lookup, and
/// naming every parameter and capture in a map took longer than running a
/// small closure.
#[derive(Debug, Clone)]
struct CompiledBindings {
    params: ParamNames,
    /// The parameters' values. One without a value is Null.
    args: Vec<Val>,
    /// What a closure captured. A parameter of the same name comes first.
    captured: crate::lang::bytecode::ClosureEnv,
}

/// Where the parameter names of a compiled call are.
#[derive(Debug, Clone)]
enum ParamNames {
    Function(Arc<BytecodeProgram>, FunctionId),
    Lambda(Arc<crate::lang::bytecode::LambdaCode>),
}

impl CompiledBindings {
    fn param_names(&self) -> &[String] {
        match &self.params {
            ParamNames::Function(program, id) => program
                .functions
                .get(*id as usize)
                .map_or(&[], |function| &function.param_names),
            ParamNames::Lambda(code) => &code.parameters,
        }
    }

    fn get(&self, name: &str) -> Option<&Val> {
        static MISSING: Val = Val::Null;
        // Of two parameters with one name, the last is bound.
        match self.param_names().iter().rposition(|param| param == name) {
            Some(position) => Some(self.args.get(position).unwrap_or(&MISSING)),
            None => self.captured.get(name),
        }
    }
}

/// Lexical scope for proper variable resolution
#[derive(Debug, Clone)]
pub struct LexicalScope {
    /// Variables in this scope (ordered by insertion)
    variables: NameMap<String, Val>,
    /// For a compiled call's frame, what it binds, until something writes
    /// to the frame (see `LexicalScope::variables_mut`).
    compiled: Option<Box<CompiledBindings>>,
    /// The variables a part was taken out of, as a bit for each of the first
    /// 64 (see `VirtualMachine::take_field`). Only the loads the plan marked
    /// for it may read one.
    holed: u64,
    /// Local type implementations in this scope: (source_type, target_type) -> implementation_function_name
    local_implementations: NameMap<(String, String), String>,
    /// The frame of a call to a top-level function. A name lookup that
    /// reaches it goes on to the namespace, never into the caller's frames.
    /// Frames of lambdas and of functions defined in another function's body
    /// aren't boundaries: their lookups continue into their definer's frames.
    is_boundary: bool,
    /// Unique across VMs, so a `FrameLink` can tell whether this scope is
    /// still the one it was created in.
    frame_id: u64,
    /// For a lambda call's frame, where the lambda was created: lookups
    /// continue there instead of in the caller's frames.
    link: Option<crate::lang::bytecode::FrameLink>,
    /// The frame of a call (a function's or a lambda's), not a scope a call
    /// opens inside its frame, such as a flow's.
    call: bool,
    /// For the scope that holds the captures of a closure over a function
    /// declared in a body: that function's qualified name. The frames of
    /// its calls continue their lookups here.
    closure_of: Option<Arc<str>>,
    /// The record of the declarations a call has made, for the closures it
    /// made before one their code reaches (see `bytecode::Family`). On a
    /// call's frame it is that call's own once `owns_family` is set; until
    /// then, and on the scope that holds a closure's captures, it is the
    /// record the running closure holds. `None` for nearly every scope.
    family: Option<Arc<crate::lang::bytecode::Family>>,
    /// Whether `family` is the record of this frame's own call.
    owns_family: bool,
    /// For the frame of a function call: the function.
    function: Option<FunctionId>,
}

/// Flow execution context
#[derive(Debug, Clone)]
pub struct FlowContext {
    /// Unique identifier for this flow execution
    flow_id: uuid::Uuid,
    /// Call ID for inline flow tracking (used for call:start/call:stop events)
    call_id: Option<uuid::Uuid>,
    /// Start time for inline flow tracking
    start_time: Option<chrono::DateTime<chrono::Utc>>,
    /// Type of flow being executed
    flow_type: FlowType,
    /// Result modifier for this flow
    _result_modifier: FlowResultModifier,
    /// Variables referenced in this flow (for result collection)
    _flow_variables: Vec<String>,
    /// Variables referenced during flow execution (name -> value)
    flow_variable_refs: Vec<(String, Val)>,

    /// Conditional branch results (for cond flows) — Arc<str> branch names avoid alloc
    cond_branch_results: Vec<(Arc<str>, Val)>,
    /// Whether any branch has executed (for cond short-circuiting)
    cond_branch_executed: bool,
    /// Current branch name (for tracking which branch calls are made in) — Arc<str> avoids alloc
    current_branch: Option<Arc<str>>,

    /// Pipe step results (for pipe flows with result modifiers)
    pipe_step_results: Vec<(String, Val)>,

    /// A parallel flow's deferred bindings, run when it ends. Kept with the
    /// flow, so a flow or parallel flow nested in it (a side-effect `cond`,
    /// a lambda's own `parallel`) leaves them alone.
    parallel: Option<Box<ParallelFlowContext>>,
}

/// A call of a function that is running, while calls are traced or counted.
#[derive(Debug, Clone)]
struct CallContext {
    /// Nil for a call that is only counted.
    call_id: Uuid,
    function: FunctionId,
    /// Call depth (0 = top-level, 1 = first nested call, etc.)
    call_depth: usize,
    /// When the call started. A call that is only counted doesn't say.
    start_time: chrono::DateTime<chrono::Utc>,
}

/// How a VM traces its calls, and what it needs to.
enum CallTrace {
    /// To be found out by the next call: the emitter or the run changed.
    Unknown,
    Off,
    Recording(Option<Arc<CallCap>>),
    /// The run has passed its cap.
    Counting(CallCounter),
}

/// Deferred variable thunk for TRUE parallel execution
#[derive(Debug, Clone)]
struct DeferredVarThunk {
    var_name: String,
    /// Thunk (zero-arg lambda) to evaluate - contains LambdaInfo
    thunk: Val,
}

/// Context for parallel flow execution
#[derive(Debug, Clone)]
struct ParallelFlowContext {
    /// Deferred variable thunks to be evaluated in parallel
    deferred_thunks: Vec<DeferredVarThunk>,
    /// Dependency levels: [[var_a, var_b], [var_c]]
    /// Variables in the same inner vec can execute in parallel
    dependency_levels: Vec<Vec<String>>,
    /// Whether we've captured the metadata yet
    metadata_captured: bool,
}

impl LexicalScope {
    /// Root global namespace scope placed at `scope_stack[0]`. Always carries
    /// `frame_id = 0` (reserved below `NEXT_FRAME_ID`'s starting value of `1`)
    /// so `FrameLink::TOP_LEVEL` links top-level lambdas to this root scope
    /// deterministically across VMs without per-VM mutation.
    pub fn root_namespace() -> Self {
        Self {
            variables: NameMap::default(),
            compiled: None,
            holed: 0,
            local_implementations: NameMap::default(),
            is_boundary: false,
            frame_id: 0,
            link: None,
            call: false,
            closure_of: None,
            family: None,
            owns_family: false,
            function: None,
        }
    }

    pub fn new(scope_type: ScopeType, _parent_depth: Option<usize>) -> Self {
        Self {
            variables: NameMap::default(),
            compiled: None,
            holed: 0,
            local_implementations: NameMap::default(),
            is_boundary: false,
            frame_id: NEXT_FRAME_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            link: None,
            call: scope_type == ScopeType::Function,
            closure_of: None,
            family: None,
            owns_family: false,
            function: None,
        }
    }

    /// The frame of a compiled call. Its code keeps its locals in registers,
    /// so this frame only gives its name lookups their parameters, their
    /// captures and their boundary.
    fn compiled_frame(bindings: CompiledBindings, is_boundary: bool) -> Self {
        let mut frame = Self::new(ScopeType::Function, None);
        frame.is_boundary = is_boundary;
        frame.compiled = Some(Box::new(bindings));
        frame
    }

    /// The frame of code that sees none of its caller's variables.
    fn boundary() -> Self {
        let mut frame = Self::new(ScopeType::Function, None);
        frame.is_boundary = true;
        frame
    }

    /// This scope's variables, to write to.
    fn variables_mut(&mut self) -> &mut NameMap<String, Val> {
        if let Some(bindings) = self.compiled.take() {
            let mut args = bindings.args.iter();
            for name in bindings.param_names() {
                let value = args.next().cloned().unwrap_or(Val::Null);
                self.variables.insert(name.clone(), value);
            }
            for (name, value) in &bindings.captured {
                self.variables
                    .entry(name.clone())
                    .or_insert_with(|| value.clone());
            }
        }
        &mut self.variables
    }

    /// What `name` is bound to here, moved out or not.
    fn binding(&self, name: &str) -> Option<&Val> {
        match &self.compiled {
            Some(bindings) => bindings.get(name),
            None => self.variables.get(name),
        }
    }

    /// The value of `name` here, for a lookup no plan knows of. `Err` when
    /// it, or a part of it, was moved out.
    fn held(&self, name: &str) -> Option<Result<&Val, ()>> {
        if let Some(bindings) = &self.compiled {
            return bindings
                .get(name)
                .map(|value| (!is_moved_binding(value)).then_some(value).ok_or(()));
        }
        let (position, _, value) = self.variables.get_full(name)?;
        let whole = !is_moved_binding(value) && !is_holed(self.holed, position);
        Some(whole.then_some(value).ok_or(()))
    }

    /// Bind `name`, in place of what it was bound to here.
    fn bind(&mut self, name: String, value: Val) {
        let (position, _) = self.variables_mut().insert_full(name, value);
        if position < 64 {
            self.holed &= !(1 << position);
        }
    }

    /// Add a local type implementation to this scope
    pub fn add_local_implementation(
        &mut self,
        source_type: String,
        target_type: String,
        implementation_function_name: String,
    ) {
        self.local_implementations
            .insert((source_type, target_type), implementation_function_name);
    }

    /// Get a local type implementation from this scope
    pub fn get_local_implementation(
        &self,
        source_type: &str,
        target_type: &str,
    ) -> Option<&String> {
        self.local_implementations
            .get(&(source_type.to_string(), target_type.to_string()))
    }
}

/// A `&'static Val` of a string literal, for the representation keys
/// (`$type`, `$val`, ...) read and written on hot paths: built once, where
/// `Val::from` allocates on every use.
macro_rules! static_key {
    ($key:literal) => {{
        static KEY: std::sync::OnceLock<Val> = std::sync::OnceLock::new();
        KEY.get_or_init(|| Val::from($key))
    }};
}

/// The contents of `storage` when nothing else holds it. A cache that knows
/// it by its `ShapeIdentity` is no holder, and forgets it here.
fn sole_holder<T: Clone>(storage: &mut Arc<T>) -> Option<&mut T> {
    if Arc::strong_count(storage) != 1 {
        return None;
    }
    Some(Arc::make_mut(storage))
}

/// Take the Vec or Map at `key` out of `object`, to be written and put back
/// there (`moves::flag::PART`). Null keeps its place. A part that is
/// not worth taking stays, and is copied. `None`, with nothing taken, when
/// something else holds the object too, or when reading the part does more
/// than look it up. Compiled code takes parts with it too.
pub(crate) fn take_part_of(object: &mut Val, key: &Val) -> Option<Val> {
    replace_part_of(object, key, Val::Null).map(|(part, _)| part)
}

/// [`take_part_of`], for a part that is not read there again
/// (`moves::flag::FIELD`). What it leaves fails a read. Also whether it left
/// that, and not the part it copied.
pub(crate) fn take_field_of(object: &mut Val, key: &Val) -> Option<(Val, bool)> {
    // Reading a part looks through every constructed value around it, and a
    // spread, which may come next, only through the outermost.
    if let Val::Map(map) = &*object
        && crate::val::is_tagged_wrapper(map)
        && let Some(Val::Map(held)) = map.get(static_key!("$val"))
        && crate::val::hot_tag(held).is_some()
    {
        return None;
    }
    replace_part_of(object, key, Val::Box(Box::new(MovedBinding)))
}

/// Take the part at `key` out of `object`, leaving `hole` in its place. The
/// flag is false when the part was copied, and stayed.
fn replace_part_of(object: &mut Val, key: &Val, hole: Val) -> Option<(Val, bool)> {
    fn part<'a>(object: &'a mut Val, key: &Val) -> Option<&'a mut Val> {
        match object {
            Val::Map(map) => {
                let wrapped = match crate::val::hot_tag(map) {
                    None => false,
                    Some("::hot::type/Result.Ok" | "::hot::type/Result.Err") => return None,
                    Some(_) if crate::val::is_tagged_wrapper(map) => true,
                    Some(_) => return None,
                };
                let map = sole_holder(map)?;
                if wrapped {
                    part(map.get_mut(static_key!("$val"))?, key)
                } else {
                    map.get_mut(key)
                }
            }
            Val::Vec(items) if items.shares_items() => None,
            Val::Vec(items) => {
                let index = match key {
                    Val::Int(index) => usize::try_from(*index).ok()?,
                    Val::Str(index) => index.parse().ok()?,
                    _ => return None,
                };
                sole_holder(items)?.get_mut(index)
            }
            _ => None,
        }
    }
    let part = part(object, key)?;
    if is_takeable(part) {
        return (!part.is_err()).then(|| (std::mem::replace(part, hole), true));
    }
    match part {
        Val::Null | Val::Box(_) | Val::Map(_) => None,
        // Looking it up again would find the same.
        _ => Some((part.clone(), false)),
    }
}

/// Default number of engine threads for parallel execution
pub const DEFAULT_ENGINE_THREADS: usize = 4;

/// One overload in a same-arity overload set (see `OverloadSet`).
struct OverloadCandidate {
    function_id: FunctionId,
    /// Declared parameter types (`Str`, `Int | Dec`, `Str?`, ...), each member
    /// resolved in the overload's namespace (`::a/Type`), with unions and
    /// aliases of declared types replaced by their members.
    param_types: Vec<String>,
    /// For each parameter, the members of its type that are tested against
    /// the argument: refinements, literal unions and aliases of them.
    tested: Vec<Vec<String>>,
    /// Each parameter's type with what it says of a collection's contents,
    /// when the set is told apart by those (see `OverloadSet::by_contents`).
    contents: Vec<ContentsType>,
    lazy_params: Vec<bool>,
}

/// A declared type as the contents of a collection are ranked by it.
#[derive(Clone, PartialEq, Eq)]
struct ContentsType {
    /// The type and its tested members, as `dispatch_param_type` resolves it.
    param: String,
    tested: Vec<String>,
    /// Its `Vec` and `Map` members, with the types they are written with:
    /// `[Str, Int]` for `Map<Str, Int>`, and none for a bare `Map`.
    collections: Vec<(&'static str, Vec<ContentsType>)>,
}

/// The same-arity overloads registered under one `name/N` key prefix: those
/// with typed signature keys (`name/N:T1,T2`) plus the untyped one that owns
/// `name/N`.
struct OverloadSet {
    prefix: String,
    arity: usize,
    /// Its overloads take a rest parameter, so a call can pass one argument
    /// fewer than `arity`, or any number more.
    variadic: bool,
    candidates: Vec<OverloadCandidate>,
    /// Some parameter's type is tested against its argument, so a choice
    /// depends on the values and not only their types.
    tested: bool,
    /// Two overloads declare the same collection with different contents
    /// (`Vec<Int>` and `Vec<Str>`) at one parameter, so what an argument
    /// holds can settle a tie between them.
    by_contents: bool,
}

/// What the VMs of a run have read from their program to dispatch calls. A
/// branch's VM takes from here what it would otherwise read again, and keeps
/// it in its own caches.
#[derive(Default)]
struct DispatchTables {
    param_types: parking_lot::RwLock<AHashMap<FunctionId, Option<Arc<[String]>>>>,
    overload_sets: parking_lot::RwLock<AHashMap<FunctionId, Option<Arc<OverloadSet>>>>,
    constraint_specs: parking_lot::RwLock<Arc<constraints::ConstraintSpecCache>>,
}

/// A table a VM took from [`DispatchTables`]: every call clones it, and would
/// contend with the other branches for the shared count.
#[allow(clippy::redundant_allocation)]
type TakenTable<T> = std::rc::Rc<Arc<T>>;

/// The overload that takes a call's arguments best by their types.
#[derive(Clone)]
struct OverloadChoice {
    function_id: FunctionId,
    /// It and the others that take them as well, when the set is told apart
    /// by contents (see `OverloadSet::by_contents`).
    tied: Option<std::rc::Rc<[FunctionId]>>,
}

impl OverloadChoice {
    fn only(function_id: FunctionId) -> Self {
        Self {
            function_id,
            tied: None,
        }
    }
}

impl OverloadSet {
    /// Whether a choice reads the argument values, so that one made for a
    /// call says nothing of the next with the same argument types.
    fn reads_values(&self) -> bool {
        self.tested || self.by_contents
    }
}

/// How specifically a declared parameter type accepts an argument; lower is
/// more specific. A refinement (`Pos type Int where …`) or literal union the
/// argument satisfies is more specific than its base type.
const OVERLOAD_RANK_REFINED: u32 = 0;
const OVERLOAD_RANK_EXACT: u32 = 1;
/// A union or nullable type naming the argument's type, a record at `Map`,
/// or a plain Map at a record.
const OVERLOAD_RANK_LOOSE: u32 = 2;
/// A type the parameter converts the argument to: an `Int` at `Dec`, a
/// whole `Dec` at `Int`, a type over a built-in one at that built-in one, a
/// built-in value at a type over it. Behind a union naming the argument's
/// own type, so `(x: Int | Str)` takes 1 over `(x: Dec)`.
const OVERLOAD_RANK_CONVERT: u32 = 3;
const OVERLOAD_RANK_ANY: u32 = 4;
/// A type name no declaration here resolves. It accepts, as gradual typing
/// does, behind `Any`; see `OverloadFit`.
const OVERLOAD_RANK_UNKNOWN: u32 = 5;
/// A built-in type the argument reaches only through an arrow. It outweighs any
/// number of parameters that accept their arguments as they are.
const OVERLOAD_RANK_ARROW: u32 = 1 << 16;

/// How an overload accepts a call's arguments.
#[derive(Clone, Copy)]
struct OverloadFit {
    function_id: FunctionId,
    /// Summed rank over the parameters.
    rank: u32,
    /// An arrow converts one of the arguments.
    arrow: bool,
    /// A tagged argument is at a custom type that isn't its own and has no
    /// arrow to it, so it fits only if that type turns out to be an alias.
    unknown: bool,
    /// Every parameter declares its argument's own type, which beats an enum
    /// declared for a variant of it.
    own_types: bool,
}

/// What overload dispatch reads of an argument besides its type name (see
/// `dispatch_type_name`): what a parameter's check makes of the value.
#[derive(Clone, Copy, Default, PartialEq, Eq, Hash)]
struct ArgShape {
    /// Structurally a Map (see `dispatch_is_map`).
    map: bool,
    /// A Dec with a fraction, or a type over a built-in one holding one: an
    /// `Int` parameter refuses it.
    fractional: bool,
    /// A type over a built-in one holding null (`OptInt(null)`): a `Null`
    /// or nullable (`Int?`) parameter takes it, and no other built-in one.
    holds_null: bool,
}

impl OverloadCandidate {
    /// The overload's fit, or `None` when a parameter does not accept its
    /// argument. `names` are the arguments' dispatch type names, `shapes` what
    /// else dispatch reads of them, and `arrow_to` whether a tagged argument
    /// has an implicit arrow to a declared type.
    fn fit(
        &self,
        names: &[std::borrow::Cow<'_, str>],
        shapes: &[ArgShape],
        variadic: bool,
        arrow_to: impl Fn(&str, &str) -> bool,
        rank: impl Fn(usize, &str, &str, ArgShape) -> Option<u32>,
    ) -> Option<OverloadFit> {
        if !variadic && self.param_types.len() != names.len() {
            return None;
        }
        // `coerce_call_args` converts only when each argument has its parameter.
        let coerces = self.param_types.len() == names.len();
        // A rest parameter's type is each of its values' type.
        let rest = self.param_types.len().saturating_sub(1);
        let mut fit = OverloadFit {
            function_id: self.function_id,
            rank: 0,
            arrow: false,
            unknown: false,
            own_types: true,
        };
        for (i, name) in names.iter().enumerate() {
            let param = if variadic { i.min(rest) } else { i };
            let declared = self.param_types.get(param)?;
            if self.lazy_params.get(param).copied().unwrap_or(false) {
                // Lazy arguments arrive as thunks, so their type is unknown.
                fit.rank += OVERLOAD_RANK_ANY;
                fit.own_types = false;
                continue;
            }
            fit.own_types &= declared.as_str() == name.as_ref();
            let rank = rank(
                i,
                declared,
                name,
                shapes.get(i).copied().unwrap_or_default(),
            );
            let arrow = coerces
                && matches!(rank, None | Some(OVERLOAD_RANK_UNKNOWN))
                && arrow_to(name, declared);
            fit.arrow |= arrow;
            fit.rank += match rank {
                Some(OVERLOAD_RANK_UNKNOWN) => {
                    fit.unknown |= !arrow && is_tagged_dispatch_name(name);
                    OVERLOAD_RANK_ANY
                }
                Some(rank) => rank,
                None if arrow => OVERLOAD_RANK_ARROW,
                None => return None,
            };
        }
        Some(fit)
    }
}

/// Whether a dispatch type name (see `dispatch_type_name`) is a value's type
/// tag. An Err isn't converted: it is passed on as it is.
fn is_tagged_dispatch_name(name: &str) -> bool {
    !matches!(
        name,
        "Str"
            | "Int"
            | "Dec"
            | "Bool"
            | "Null"
            | "Vec"
            | "Map"
            | "Bytes"
            | "Byte"
            | "Fn"
            | "Namespace"
            | "Iter"
            | "Any"
            | "::hot::type/Result.Err"
    )
}

/// Whether a declared type names the argument's type or, for an enum, a variant
/// of it (`Shape.Circle`). Two qualified names must match in full: same-named
/// types in two namespaces are different types. A built-in type matches by
/// its short name, and never a declared type that shares it
/// (`::hot::store/Map` is no `Map`).
fn declared_type_matches(declared: &str, actual: &str) -> bool {
    let (declared, actual) = match (builtin_type_name(declared), builtin_type_name(actual)) {
        (Some(declared), Some(actual)) => (declared, actual),
        (None, None) => (declared, actual),
        _ => return false,
    };
    declared == actual
        || actual
            .strip_prefix(declared)
            .is_some_and(|rest| rest.starts_with('.'))
}

fn short_type_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// The short name of a built-in type, written bare (`Int`, as dispatch
/// names an untagged argument) or qualified with its core namespace
/// (`::hot::type/Int`, `::hot::iter/Iter`). `None` for a declared type.
fn builtin_type_name(path: &str) -> Option<&str> {
    if path == "::hot::iter/Iter" {
        return Some("Iter");
    }
    let name = path.strip_prefix("::hot::type/").unwrap_or(path);
    (!name.starts_with("::")).then_some(name)
}

/// What `overload_param_rank` knows of the program's types.
struct RankTypes<'a> {
    program: &'a BytecodeProgram,
    /// Whether the argument satisfies a tested member of the declared type
    /// (see `OverloadCandidate::tested`); `None` for any other member.
    tested: &'a dyn Fn(&str) -> Option<bool>,
}

/// Whether a member of a union annotation is a literal (`"apple"`, `3`,
/// `true`), which a value is tested against.
fn is_literal_type_member(member: &str) -> bool {
    member.starts_with('"')
        || member.starts_with('\'')
        || member.starts_with(|c: char| c.is_ascii_digit() || c == '-')
        || matches!(member, "true" | "false")
}

/// Whether a built-in type name is one a dispatch name can be.
fn is_builtin_dispatch_type(name: &str) -> bool {
    matches!(
        name,
        "Str"
            | "Int"
            | "Dec"
            | "Bool"
            | "Null"
            | "Vec"
            | "Map"
            | "Bytes"
            | "Byte"
            | "Fn"
            | "Namespace"
            | "Var"
            | "Iter"
    )
}

/// Whether a parameter type member (resolved, generics dropped) is a
/// built-in type a parameter checks on entry (see `plain_param_spec`):
/// `Fn` and a declared type that shares a built-in's name are not.
fn is_entry_checked_builtin(path: &str) -> bool {
    let name = path.strip_prefix("::hot::type/").unwrap_or(path);
    matches!(
        name,
        "Str" | "Int" | "Dec" | "Bool" | "Null" | "Vec" | "Map" | "Bytes" | "Byte"
    )
}

/// Rank how the declared parameter type `declared` accepts an argument with
/// dispatch type name `actual`, as the parameter's check would take it: a
/// refinement or literal union by testing the argument, a declared record,
/// enum, variant or type over a built-in one by its tag, a built-in type with
/// the conversions a parameter makes. A name no declaration resolves accepts,
/// behind `Any`.
fn overload_param_rank(
    declared: &str,
    actual: &str,
    shape: ArgShape,
    types: &RankTypes<'_>,
) -> Option<u32> {
    let declared = declared.trim();
    if declared.is_empty() || declared == "Any" || actual == "Any" {
        return Some(OVERLOAD_RANK_ANY);
    }
    let (body, nullable) = match declared.strip_suffix('?') {
        Some(body) => (body, true),
        None => (declared, false),
    };
    // What a type over a built-in one holds is what the parameter receives:
    // `OptInt(null)` and `Box(null)` are null at `x: Int?`.
    if nullable && (actual == "Null" || shape.holds_null) {
        return Some(OVERLOAD_RANK_LOOSE);
    }
    let members = split_top_level(body, '|');
    let single = members.len() == 1 && !nullable;
    let mut best: Option<u32> = None;
    let mut unknown = false;
    for member in members {
        let path = member.split('<').next().unwrap_or(member).trim();
        // A declared type sharing a built-in's name (`::hot::store/Map`)
        // is ranked as the declared type it is.
        let name = builtin_type_name(path).unwrap_or(path);
        let rank = if name == "Any" {
            Some(OVERLOAD_RANK_ANY)
        } else if let Some(satisfied) = (types.tested)(path) {
            satisfied.then_some(if single {
                OVERLOAD_RANK_REFINED
            } else {
                OVERLOAD_RANK_LOOSE
            })
        } else if declared_type_matches(path, actual) {
            // The same type, or a variant of the declared enum (`Shape.Circle`).
            Some(if single {
                OVERLOAD_RANK_EXACT
            } else {
                OVERLOAD_RANK_LOOSE
            })
        } else if name == "Map" && shape.map {
            // A typed record is structurally a Map.
            Some(OVERLOAD_RANK_LOOSE)
        } else if actual == "Map"
            && matches!(
                types.program.resolved_type_kind(path),
                Some(crate::lang::bytecode::TypeKind::Struct { .. })
            )
        {
            // A plain Map is a record's data, as a record parameter takes it.
            Some(OVERLOAD_RANK_LOOSE)
        } else if is_builtin_dispatch_type(name) && !path.contains('.') {
            // What the parameter's check converts: a type over a built-in
            // one to the value it holds, and exact numbers.
            let held = match types.program.type_meta.get(actual).map(|meta| &meta.kind) {
                Some(crate::lang::bytecode::TypeKind::Newtype { base }) => Some(base.as_str()),
                _ => None,
            };
            // A Dec with a fraction is no Int.
            let converts = |kind: &str| {
                kind == name
                    || (kind, name) == ("Int", "Dec")
                    || ((kind, name) == ("Dec", "Int") && !shape.fractional)
            };
            let accepted = converts(actual)
                || held.is_some_and(|held| {
                    split_top_level(held, '|').into_iter().any(|kind| {
                        let optional = kind.trim().ends_with('?');
                        let kind = kind.trim().trim_end_matches('?');
                        let kind = kind.split('<').next().unwrap_or(kind).trim();
                        // What it holds is what the parameter receives.
                        if shape.holds_null {
                            name == "Null" && (optional || kind == "Any" || kind == "Null")
                        } else {
                            kind == "Any" || converts(kind)
                        }
                    })
                });
            accepted.then_some(OVERLOAD_RANK_CONVERT)
        } else if path == "::hot::type/Result" {
            // A Result parameter receives any argument as it is.
            Some(OVERLOAD_RANK_ANY)
        } else if path == "::hot::type/Result.Ok" && !actual.starts_with("::hot::type/Result.Err") {
            // Any value but an `Err` is an `Ok` (`is-ok(5)`).
            Some(OVERLOAD_RANK_LOOSE)
        } else if let Some(crate::lang::bytecode::TypeKind::Newtype { base }) =
            types.program.resolved_type_kind(path)
            && is_builtin_dispatch_type(actual)
        {
            // A type over a built-in one takes a plain value its base takes,
            // as its parameter check does (`Num type Int | Dec` takes 1).
            let accepted = split_top_level(base, '|').into_iter().any(|kind| {
                let optional = kind.trim().ends_with('?');
                let kind = kind.trim().trim_end_matches('?');
                let kind = kind.split('<').next().unwrap_or(kind).trim();
                kind == "Any"
                    || kind == actual
                    || (optional && actual == "Null")
                    || (kind, actual) == ("Dec", "Int")
                    || ((kind, actual) == ("Int", "Dec") && !shape.fractional)
            });
            accepted.then_some(OVERLOAD_RANK_CONVERT)
        } else if types.program.resolved_type_kind(path).is_some() {
            // A declared type the argument isn't.
            None
        } else {
            unknown = true;
            None
        };
        best = match (best, rank) {
            (Some(best), Some(rank)) => Some(best.min(rank)),
            (best, rank) => best.or(rank),
        };
    }
    best.or(unknown.then_some(OVERLOAD_RANK_UNKNOWN))
}

/// Split `s` on `sep` outside `<...>`, where type parameters can contain it.
pub(crate) fn split_top_level(s: &str, sep: char) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut start = 0;
    for (i, c) in s.char_indices() {
        match c {
            '<' => depth += 1,
            '>' => depth = depth.saturating_sub(1),
            c if c == sep && depth == 0 => {
                parts.push(&s[start..i]);
                start = i + c.len_utf8();
            }
            _ => {}
        }
    }
    parts.push(&s[start..]);
    parts
}

/// Copy-on-write namespace variable registry shared across cached VM runs and
/// parallel worker branches via `Arc`.
pub type NamespaceVars = indexmap::IndexMap<String, Arc<indexmap::IndexMap<String, Val>>>;

std::thread_local! {
    /// Proof set by a worker right before invoking the VM that `(org_id, env_id, run_id)`
    /// was just durably admitted via `Run::admit_executions` or
    /// `Task::claim_for_worker_with_quota`. This covers quota only. Each new
    /// VM still checks current environment and account lifecycle.
    static PRE_ADMITTED_EXECUTION: std::cell::Cell<Option<(uuid::Uuid, uuid::Uuid, uuid::Uuid)>> =
        const { std::cell::Cell::new(None) };
}

/// Thread-local guard scoping a pre-admitted `(org_id, env_id, run_id)` proof
/// for a single VM invocation. Restores the prior value on drop.
pub struct PreAdmittedExecutionGuard {
    previous: Option<(uuid::Uuid, uuid::Uuid, uuid::Uuid)>,
    _not_send: std::marker::PhantomData<*const ()>,
}

impl Drop for PreAdmittedExecutionGuard {
    fn drop(&mut self) {
        PRE_ADMITTED_EXECUTION.with(|cell| cell.set(self.previous));
    }
}

/// Record that the worker already durably admitted `(org_id, env_id, run_id)`
/// for the VM execution running inside this guard.
pub fn enter_pre_admitted_execution(
    org_id: uuid::Uuid,
    env_id: uuid::Uuid,
    run_id: uuid::Uuid,
) -> PreAdmittedExecutionGuard {
    let previous = PRE_ADMITTED_EXECUTION.with(|cell| cell.replace(Some((org_id, env_id, run_id))));
    PreAdmittedExecutionGuard {
        previous,
        _not_send: std::marker::PhantomData,
    }
}

fn current_pre_admitted_execution() -> Option<(uuid::Uuid, uuid::Uuid, uuid::Uuid)> {
    PRE_ADMITTED_EXECUTION.with(|cell| cell.get())
}

/// A VM's configuration, and what the VM reads from it.
#[derive(Clone)]
struct VmSettings {
    conf: Val,
    thread_count: usize,
    isolation_enabled: bool,
    jit: JitConfig,
    code_memory_status: CodeMemoryStatus,
}

impl VmSettings {
    fn new(conf: Val) -> Self {
        Self {
            // Matches hot.engine.threads in hot.hot
            thread_count: conf
                .get_int_or_default("engine.threads", DEFAULT_ENGINE_THREADS as i64)
                .max(1) as usize,
            // Matches hot.engine.isolation in hot.hot
            isolation_enabled: conf.get_bool_or_default("engine.isolation", false),
            jit: JitConfig::from_conf(&conf),
            code_memory_status: CodeMemoryStatus::detect(),
            conf,
        }
    }
}

/// What the VMs that run a VM's `parallel` branches or `pmap` workers start
/// with (see [`VirtualMachine::fork`]).
pub(crate) struct VmFork {
    program: Arc<BytecodeProgram>,
    hot_ast: Option<Arc<crate::lang::ast::HotAst>>,
    function_mapping: Arc<IndexMap<String, FunctionId>>,
    core_functions: Arc<IndexMap<String, FunctionId>>,
    type_implementations: Arc<IndexMap<(String, String), String>>,
    core_variables: Arc<CoreVariableRegistry>,
    dispatch_tables: Arc<DispatchTables>,
    settings: VmSettings,
    host_context: Arc<VmHostContext>,
    namespace_variables: Arc<NamespaceVars>,
    current_namespace: String,
    parallel_depth: usize,
    call_depth: usize,
}

impl VmFork {
    /// A VM for one branch or worker.
    pub(crate) fn vm(&self) -> VirtualMachine {
        let mut vm = VirtualMachine::with_settings(
            Arc::clone(&self.program),
            self.hot_ast.clone(),
            Arc::clone(&self.function_mapping),
            Arc::clone(&self.core_functions),
            Arc::clone(&self.type_implementations),
            Arc::clone(&self.core_variables),
            self.settings.clone(),
        );
        vm.dispatch_tables = Arc::clone(&self.dispatch_tables);
        vm.inherit_host_context(&self.host_context);
        // It runs the program without initializing its namespaces, so it
        // needs them as they are: a branch can call functions that switch
        // namespaces and read package-level constants.
        vm.namespace_variables = Arc::clone(&self.namespace_variables);
        vm.current_namespace = self.current_namespace.clone();
        vm.inherit_parallel_depths(self.parallel_depth, self.call_depth);
        vm
    }

    /// Define `variables` in the current namespace of the VMs to come.
    fn define(&mut self, variables: &IndexMap<String, Val>) {
        for (name, value) in variables {
            insert_into_namespaces(
                &mut self.namespace_variables,
                &self.current_namespace,
                name.clone(),
                value.clone(),
            );
        }
    }
}

/// Insert a variable into `namespace` using copy-on-write on the shared
/// `NamespaceVars` map so untouched static namespaces remain zero-copy shared.
fn insert_into_namespaces(
    namespaces: &mut Arc<NamespaceVars>,
    namespace: &str,
    name: String,
    value: Val,
) {
    let outer = Arc::make_mut(namespaces);
    if let Some(ns_arc) = outer.get_mut(namespace) {
        Arc::make_mut(ns_arc).insert(name, value);
    } else {
        let mut ns_map = IndexMap::new();
        ns_map.insert(name, value);
        outer.insert(namespace.to_string(), Arc::new(ns_map));
    }
}

/// High-performance virtual machine for Hot bytecode
pub struct VirtualMachine {
    pub program: Arc<BytecodeProgram>,
    /// The program this VM ran before it went on with all of hot-std (see
    /// `library`).
    started_with: Option<Arc<BytecodeProgram>>,
    registers: Vec<Val>,
    /// Base offset in `registers` for the currently executing frame (0 for
    /// top-level `entry_point`; pushed to `registers.len()` per function/lambda call).
    register_base: usize,
    /// Baseline register capacity for the entry context
    initial_register_capacity: usize,
    /// Instrumentation: peak registers vector length observed during execution
    peak_registers_len: usize,
    /// Instrumentation: peak total namespace variable key count observed
    peak_namespace_var_count: usize,
    instruction_pointer: usize,
    /// Lexical scope stack for proper variable resolution
    scope_stack: Vec<LexicalScope>,

    /// Flow context stack for nested flows
    flow_contexts: Vec<FlowContext>,
    /// Depth of `flow_contexts` when the running function or lambda body
    /// began. The contexts below it are its callers' flows, which collect
    /// only their own bindings (see `own_flow_context_mut`).
    flow_frame_base: usize,
    /// Call context stack for tracking function invocations and runtime paths
    call_stack: Vec<CallContext>,
    call_trace: CallTrace,
    /// How many calls compiled code has open to itself, below the call the VM
    /// is running for it. They have no context in `call_stack`.
    native_calls_open: usize,
    /// Hot AST for namespace and metadata access
    hot_ast: Option<Arc<crate::lang::ast::HotAst>>,
    /// Qualified names whose AST initializers `lookup_qualified_variable`
    /// is evaluating, innermost last, so a value cycle across namespaces
    /// is an error instead of unbounded recursion.
    ast_initializers_in_progress: Vec<String>,
    /// Debug: Current function name for correlation
    /// The function whose instructions ran last, for error reports.
    current_debug_function: Option<FunctionId>,
    /// Function name to ID mapping from compiler (ordered for consistent resolution)
    function_mapping: Arc<IndexMap<String, crate::lang::bytecode::FunctionId>>,
    /// Core functions registry for call-lib access (ordered)
    core_functions: Arc<IndexMap<String, crate::lang::bytecode::FunctionId>>,
    /// Core variables registry for metadata-driven auto-import
    core_variables: Arc<CoreVariableRegistry>,
    /// Type implementations for dispatch: (source_type, target_type) -> constructor_function_name (ordered)
    type_implementations: Arc<IndexMap<(String, String), String>>,
    /// Global namespace variables registry: namespace -> (variable_name -> value)
    pub(crate) namespace_variables: Arc<NamespaceVars>,
    /// Simple namespace registry for context variables: variable_name -> value
    pub namespace_registry: AHashMap<String, Val>,
    /// Current namespace for variable storage
    pub(crate) current_namespace: String,
    /// Engine event emitter for variable tracking
    emitter: Option<Arc<dyn crate::lang::emitter::EngineEventEmitter>>,
    /// Clears what the thread keeps to record values again, once this VM goes.
    _thread_records: crate::lang::emitter::database::ThreadRecords,
    /// Execution context for emitter events
    execution_context: Option<crate::lang::event::ExecutionContext>,
    /// Last durable admission on this VM; retries also deduplicate in SQL.
    admitted_execution: Option<(uuid::Uuid, uuid::Uuid, uuid::Uuid)>,
    /// When this VM last confirmed its environment admits new durable work.
    work_admitted_at: Option<std::time::Instant>,
    /// Database pool for file storage and other operations
    database_pool: Option<Arc<crate::db::DatabasePool>>,
    /// File storage backend for file operations
    file_storage: Option<Arc<dyn crate::file_storage::FileStorage>>,
    /// Persistent store backend for ::hot::store functions
    store: Option<Arc<dyn crate::store::Store>>,
    /// Embedding provider for ::hot::store search
    embedding_provider: Option<Arc<dyn crate::store::embedding::EmbeddingProvider>>,
    /// Run start time for precise timing calculations
    run_start_time: chrono::DateTime<chrono::Utc>,
    /// Run start instant for monotonic timing
    run_start_instant: std::time::Instant,
    /// Event publisher for user-defined events
    event_publisher: Option<Arc<dyn crate::lang::event::EventPublisher>>,
    /// Template literal recursion depth to prevent infinite loops
    template_recursion_depth: usize,
    /// Skip execution until we reach a CondBranchEnd with this constant ID
    /// Tuple: (branch_name, flow_stack_depth) to ensure we only skip within the correct flow
    skip_until_branch_end: Option<(ConstantId, usize)>,
    /// Skip all remaining branches in a cond/match flow after the first match.
    /// The counter tracks nested BeginFlow/EndFlow depth so we stop at the correct EndFlow.
    /// Set after a cond/match branch executes to skip condition evaluation code too.
    skip_remaining_cond_flow: Option<usize>,
    /// Function call recursion depth to prevent infinite loops
    function_call_depth: usize,
    /// Recursion depth of `execute_user_function` frames. Unlike
    /// `function_call_depth` (which counts name-dispatched calls), this counts
    /// every user-function bytecode execution regardless of dispatch path
    /// (`CallUserFunction`, thunks, JIT re-entry), so runaway recursion always
    /// hits the limit instead of overflowing the native stack.
    user_function_depth: usize,
    /// How many `parallel` flows this VM runs inside: a branch's VM is one
    /// deeper than the VM whose flow started it (see [`max_parallel_depth`]).
    parallel_depth: usize,
    /// Specific recursion depth tracking for the call function to prevent infinite recursion
    call_function_depth: usize,
    /// If true, convert runtime errors into Result-style maps instead of aborting
    pub(crate) error_capture_active: bool,
    /// Suppress automatic Result checking during lazy thunk evaluation
    /// Set while a `where` predicate runs (see `constraints`).
    constraint: Option<constraints::ConstraintGuard>,
    /// Set while a check runs as a test (`is-type`, a `match` arm): a value
    /// must be of its type as it is, with no conversion and no newtype read
    /// through to its base.
    pub(crate) exact_check: bool,
    /// Constraint specs of named types, from the program's table.
    constraint_spec_cache: Arc<constraints::ConstraintSpecCache>,
    /// What the checks read of the type names values are tagged with.
    tag_cache: std::cell::RefCell<constraints::TagCache>,
    /// Collections known to be stored by a constructor as they are.
    built_cache: built::BuiltCache,
    /// Set by `ProvenArgs` for the call that follows it.
    pub(crate) pending_proven: Option<(FunctionId, u64)>,
    /// The running call's proven arguments: its function, and the
    /// parameters whose prologue checks it skips (see `ProvenArgs`).
    entry_proven: Option<(FunctionId, u64)>,
    /// User context storage for ctx-set/ctx-get functions (VM-specific)
    pub context_storage: AHashMap<String, Val>,
    /// Set of context keys that are secrets (should be masked in logs/db)
    pub secret_keys: AHashSet<String>,
    /// Hashes of the `ctx` defaults this run uses: values in source code, not
    /// secrets, even under a key declared secret.
    pub ctx_default_hashes: AHashSet<u64>,
    /// Engine configuration, and the thread count, isolation mode and JIT
    /// configuration read from it.
    settings: VmSettings,
    /// Function dispatch cache: maps (function_name_hash, arity) → FunctionId.
    /// Avoids repeated string formatting and multi-map probing in unified_function_lookup.
    /// Populated lazily on first resolution; valid for the lifetime of the program.
    dispatch_cache: AHashMap<u64, FunctionId>,
    /// Per-function-id cache of declared parameter type names, recovered from
    /// the typed signature key in `function_mapping` (`name/N:T1,T2,...`).
    /// `None` means the function is untyped (no typed signature was registered);
    /// populated lazily on first call so we don't pay the lookup cost twice.
    /// Used by the `CallUserFunction` opcode handler to apply implicit
    /// `Source -> Target` coercions when the runtime arg types differ from
    /// the declared param types (the type checker has already vetted the call).
    coercion_param_cache: AHashMap<FunctionId, Option<TakenTable<[String]>>>,
    /// The arrow `implicit_arrow` found for a value type and parameter type,
    /// misses included: a scan of the arrows for each call is too slow.
    coercion_target_cache: AHashMap<String, AHashMap<String, Option<(String, String)>>>,
    /// Per-function-id cache of the same-arity overload set a function belongs
    /// to (`None` when it has no same-arity siblings), used for runtime
    /// overload dispatch (`overload_for_args`).
    overload_set_cache: AHashMap<FunctionId, Option<TakenTable<OverloadSet>>>,
    /// Where these two caches, and `constraint_spec_cache`, look first.
    dispatch_tables: Arc<DispatchTables>,
    /// Overload chosen per (resolved function, runtime argument type names)
    /// hash, so repeated calls skip ranking.
    /// `None` where no overload accepts the arguments' types.
    overload_choice_cache: AHashMap<u64, Option<OverloadChoice>>,
    /// Indices into `function_mapping` sorted by key, so the keys sharing a
    /// `name/N` prefix are found by binary search. Built on first use or
    /// shared directly from `CachedBytecode`.
    sorted_key_indices: Option<Arc<Vec<usize>>>,
    /// JIT configuration, code-memory status, and per-function profiling state.
    jit: JitRuntimeState,
    /// For each function compiled code has called: its short name when it
    /// is a core function with a direct path (see `core_fast_name`).
    core_fast_names: AHashMap<FunctionId, Option<&'static str>>,
    /// The functions that only wrap a native, which calls reach directly.
    native_wrappers: native_wrapper::NativeWrappers,
    /// Per-function cache of detected HOF fusion pipelines. The plans depend
    /// only on the function's (immutable) instruction list and the program, so
    /// they are computed once on first invocation instead of rescanning the
    /// body on every call. Keyed by `FunctionId`; a function keeps its id and
    /// its body when `self.program` is replaced (see `library`), so entries
    /// stay valid for the VM lifetime.
    hof_plan_cache:
        AHashMap<FunctionId, std::rc::Rc<[crate::lang::runtime::jit_hof::PipelinePlan]>>,
    /// Where bare calls to the core functions every tier runs natively reach
    /// another function. Computed on first use, and shared with worker VMs.
    native_core_shadows: std::cell::OnceCell<Arc<NativeCoreShadows>>,
    /// What [`core_function_name`] made of a name, `None` included: it reads
    /// every core function, and `core_functions` is replaced only where this
    /// is cleared (see `library`).
    core_name_memo: std::cell::RefCell<AHashMap<String, Option<String>>>,
    /// The variadic function a call takes that no signature or arity key
    /// names, `None` included, by `name/arity` (see
    /// `variadic_overload`). Cleared with `function_mapping` too.
    variadic_memo: std::cell::RefCell<AHashMap<String, Option<FunctionId>>>,
    /// Whether this run has read a meta value that still holds a call (see
    /// `note_meta_read`). Shared with worker VMs, which can hand one back.
    meta_calls_read: Arc<AtomicBool>,
    /// Whether this run's row is known to be in the database. Shared with
    /// worker VMs so parallel branches insert it once between them.
    run_row_memo: Arc<crate::db::run::RunRowMemo>,
    /// The zip archives read last, parsed. Shared with worker VMs, so that
    /// parallel branches reading one archive parse it once between them.
    zip_directories: Arc<crate::lang::hot::zip::Directories>,
    /// The name of a binding that was read after its value was taken (see
    /// `note_moved_read`), until the instruction that read it fails.
    moved_read: std::cell::RefCell<Option<String>>,
    /// The variable a `LoadVar` marked `moves::flag::FIELD` has just read
    /// (its scope, and its position there), for the property access after it.
    /// `None` when that access must leave the variable whole.
    field_source: Option<(usize, usize)>,
    /// The program's closures over functions declared in bodies, by the
    /// function's qualified name, to their constants: for the first
    /// `.0` constants of the program (see `stand_in_closure`).
    local_closures: std::cell::RefCell<(usize, AHashMap<String, usize>)>,
    /// Whether the function a local declaration is named after stores it
    /// (see `owner_function_stores_local`), by the declaration's qualified
    /// name, for the `.0` functions the program had when it was worked out.
    stored_locals: std::cell::RefCell<(usize, AHashMap<String, bool>)>,
    /// Where a closure over a function declared in a body sends its call,
    /// by the function's name: the name as the scope of its captures holds
    /// it and, when the last call found a signature with no sibling of its
    /// arity, that signature and its arity. For the functions the program
    /// had at the count kept with it.
    local_dispatch: (usize, AHashMap<String, LocalDispatch>),
    /// Failure state (thread-safe for parallel execution)
    failure_state: Arc<VmFailureState>,
    /// Cancellation state (thread-safe for parallel execution)
    cancellation_state: Arc<VmCancellationState>,
    /// Stream publisher for real-time stream data delivery
    stream_publisher: Option<Arc<crate::stream::StreamPubSub>>,
    /// Task queue for enqueuing task requests (set by worker infrastructure)
    task_queue: Option<Arc<crate::queue::ProcessingQueue<crate::lang::hot::task::TaskRequest>>>,
    /// Task receive channel (set by task worker when running inside a task)
    task_receiver: Option<Arc<parking_lot::Mutex<tokio::sync::mpsc::Receiver<Val>>>>,
    /// External cancellation token — checked periodically by the instruction loop.
    /// When set to `true`, the VM returns a cancellation error at the next check point.
    external_cancel: Option<Arc<AtomicBool>>,
    cancel_poll_budget: std::cell::Cell<u32>,
    /// The run's own output capture, shared with its parallel branches.
    run_capture: Arc<crate::lang::hot::io::RunCapture>,
    /// Task ID when this VM is executing inside a task worker.
    /// Used by `::hot::task/checkpoint` and `::hot::task/restore`.
    task_id: Option<uuid::Uuid>,
}

/// The types of a typed signature key: `::ns/name/1:::other/Type,Str` gives
/// `::other/Type,Str`. Names and types both contain `/` and `:`, but only the
/// arity is all digits, so the types start after `/<arity>:`. `None` for an
/// untyped key (`::ns/name/1`) or a bare name (`::ns/name`).
fn signature_key_types(key: &str) -> Option<&str> {
    key.match_indices('/').find_map(|(slash, _)| {
        let (arity, types) = key[slash + 1..].split_once(':')?;
        (!arity.is_empty() && arity.bytes().all(|b| b.is_ascii_digit())).then_some(types)
    })
}

/// Split the types of a typed signature key, `Map<Str, Int>,Str?`, at the
/// commas between parameters.
fn split_param_types(types: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut start = 0;
    for (i, c) in types.char_indices() {
        match c {
            '<' | '(' | '{' | '[' => depth += 1,
            '>' | ')' | '}' | ']' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                parts.push(types[start..i].to_string());
                start = i + 1;
            }
            _ => {}
        }
    }
    parts.push(types[start..].to_string());
    parts
}

/// The exact conversion `CheckParam` would make for `arg` at a parameter of
/// `param_type`: an `Int` to a `Dec`, or a whole `Dec` to an `Int`.
fn exact_number_for_param(arg: &Val, param_type: &str) -> Option<Val> {
    let base = param_type.strip_suffix('?').unwrap_or(param_type);
    match (base, arg) {
        ("Dec", Val::Int(n)) => Some(Val::Dec(fastnum::D256::from(*n))),
        ("Int", Val::Dec(d)) if d.floor() == *d => d.to_i64().ok().map(Val::Int),
        _ => None,
    }
}

/// Append `piece` to a template literal's text, bounding the text up front
/// with checked arithmetic, so a single template can't drive an unbounded
/// String allocation (which would call the allocator and potentially abort
/// on OOM).
fn push_template_piece(
    result: &mut String,
    piece: &str,
    max_template_bytes: usize,
) -> VmResult<()> {
    let projected_len = result
        .len()
        .checked_add(piece.len())
        .ok_or_else(|| VmError::runtime("Template literal length overflows usize".to_string()))?;
    if projected_len > max_template_bytes {
        return Err(VmError::runtime(format!(
            "Template literal too large: would produce {} bytes (limit {}). \
             Raise HOT_MAX_STRING_BYTES if this is intentional.",
            projected_len, max_template_bytes
        )));
    }
    crate::lang::runtime::limits::try_reserve_string("template literal", result, piece.len())
        .map_err(|e| VmError::runtime(e.to_string()))?;
    result.push_str(piece);
    Ok(())
}

/// The decimal digits of `n`, as `n.to_string()` writes them, in `buf`
/// rather than a String of their own.
pub(crate) fn int_digits(n: i64, buf: &mut [u8; 20]) -> &str {
    let mut magnitude = n.unsigned_abs();
    let mut at = buf.len();
    loop {
        at -= 1;
        buf[at] = b'0' + (magnitude % 10) as u8;
        magnitude /= 10;
        if magnitude == 0 {
            break;
        }
    }
    if n < 0 {
        at -= 1;
        buf[at] = b'-';
    }
    std::str::from_utf8(&buf[at..]).expect("ASCII digits")
}

/// Whether a parameter's type is a built-in one, as `is_primitive_type_expr`
/// in the type checker counts them.
fn is_primitive_param_type(param_type: &str) -> bool {
    // The usual annotation is a built-in name, bare or qualified as
    // `lookup_typed_param_signature` qualifies it: this runs for every
    // argument of every checked call, so those skip the parsing below.
    let name = param_type
        .strip_prefix("::hot::type/")
        .unwrap_or(param_type);
    if matches!(
        name,
        "Str" | "Int" | "Dec" | "Bool" | "Any" | "Vec" | "Map" | "Bytes" | "Byte" | "Null"
    ) {
        return true;
    }
    let base = param_type.strip_suffix('?').unwrap_or(param_type);
    let base = base.split('<').next().unwrap_or(base).trim();
    let base = base.strip_prefix("::hot::type/").unwrap_or(base);
    matches!(
        base,
        "Str" | "Int" | "Dec" | "Bool" | "Bytes" | "Byte" | "Null" | "Any" | "Vec" | "Map"
    )
}

type NativeFold = fn(&[Val]) -> crate::lang::hot::r#type::HotResult<Val>;

/// The native function of a core function that folds its arguments.
fn native_fold(short_name: &str) -> Option<NativeFold> {
    use crate::lang::hot::{cmp, math};
    Some(match short_name {
        "add" => math::add,
        "sub" => math::sub,
        "mul" => math::mul,
        "div" => math::div,
        "min" => math::min,
        "max" => math::max,
        "eq" => cmp::eq,
        "ne" => cmp::ne,
        "lt" => cmp::lt,
        "lte" => cmp::lte,
        "gt" => cmp::gt,
        "gte" => cmp::gte,
        _ => return None,
    })
}

fn all_numbers(args: &[Val]) -> bool {
    args.iter()
        .all(|arg| matches!(arg, Val::Int(_) | Val::Dec(_)))
}

/// A call to a core function that folds its arguments, on its native function,
/// skipping the overload that declares it, when every argument is a number.
/// Those are all the overload's parameters take, so it would pass them on as
/// they are. Any other argument takes the full call, which checks it.
///
/// `min` and `max` take this for two arguments too, as the other functions
/// here have fast paths of their own for two.
fn native_numeric_call(
    function_name: &str,
    args: &[Val],
) -> Option<crate::lang::hot::r#type::HotResult<Val>> {
    let takes_this = args.len() >= 3 || (args.len() == 2 && matches!(function_name, "min" | "max"));
    if !takes_this {
        return None;
    }
    let native = native_fold(function_name)?;
    all_numbers(args).then(|| native(args))
}

/// `native_numeric_call` for a function held as a value, as `call` and a
/// callback have it. A value names it in full, so nothing can rebind the name.
pub(crate) fn native_numeric_callback(
    function_name: &str,
    args: &[Val],
) -> Option<crate::lang::hot::r#type::HotResult<Val>> {
    if args.len() < 2 {
        return None;
    }
    let short_name = function_name
        .strip_prefix("::hot::math/")
        .or_else(|| function_name.strip_prefix("::hot::cmp/"))?;
    let native = native_fold(short_name)?;
    all_numbers(args).then(|| native(args))
}

impl VirtualMachine {
    pub fn new(
        program: Arc<BytecodeProgram>,
        hot_ast: Option<Arc<crate::lang::ast::HotAst>>,
        function_mapping: Arc<IndexMap<String, crate::lang::bytecode::FunctionId>>,
        core_functions: Arc<IndexMap<String, crate::lang::bytecode::FunctionId>>,
        type_implementations: Arc<IndexMap<(String, String), String>>,
        core_variables: Arc<CoreVariableRegistry>,
        conf: Option<Val>,
    ) -> Self {
        let mut vm = Self::with_settings(
            program,
            hot_ast,
            function_mapping,
            core_functions,
            type_implementations,
            core_variables,
            VmSettings::new(conf.unwrap_or_else(Val::map_empty)),
        );

        // Ensure the default namespace has a ns variable. Failure here would
        // indicate an internal setup bug, not user input — log and continue with
        // an empty namespace so we never panic during VM construction.
        if let Err(e) = vm.ensure_namespace_has_ns_variable("::hot::main") {
            tracing::error!(
                error = %e,
                "Failed to seed ::hot::main namespace during VM construction"
            );
        }

        vm
    }

    /// A VM with no namespaces yet.
    fn with_settings(
        program: Arc<BytecodeProgram>,
        hot_ast: Option<Arc<crate::lang::ast::HotAst>>,
        function_mapping: Arc<IndexMap<String, crate::lang::bytecode::FunctionId>>,
        core_functions: Arc<IndexMap<String, crate::lang::bytecode::FunctionId>>,
        type_implementations: Arc<IndexMap<(String, String), String>>,
        core_variables: Arc<CoreVariableRegistry>,
        settings: VmSettings,
    ) -> Self {
        let register_count = program.entry_register_count as usize;

        // Initialize with a global namespace scope
        let scope_stack = vec![LexicalScope::root_namespace()];

        tracing::debug!(
            "VM: Initializing with thread_count = {}",
            settings.thread_count
        );
        tracing::debug!(
            "VM: Isolation mode enabled = {}",
            settings.isolation_enabled
        );

        let mut jit = JitRuntimeState::with_config(
            program.functions.len(),
            settings.jit.clone(),
            settings.code_memory_status.clone(),
        );
        jit.attach_shared(&program);

        let initial_len = register_count.max(1);
        let mut registers = Vec::with_capacity(initial_len.max(64));
        registers.resize(initial_len, Val::Null);

        Self {
            program,
            started_with: None,
            registers,
            register_base: 0,
            initial_register_capacity: initial_len,
            peak_registers_len: initial_len,
            peak_namespace_var_count: 0,
            instruction_pointer: 0,
            scope_stack,

            flow_contexts: Vec::new(),
            flow_frame_base: 0,
            call_stack: Vec::new(),
            call_trace: CallTrace::Unknown,
            native_calls_open: 0,
            hot_ast,
            ast_initializers_in_progress: Vec::new(),
            current_debug_function: None,
            function_mapping,
            core_functions,
            core_variables,
            type_implementations,
            namespace_variables: Arc::new(IndexMap::new()),
            namespace_registry: AHashMap::new(),
            current_namespace: "::hot::main".to_string(),
            emitter: None,
            _thread_records: Default::default(),
            execution_context: None,
            admitted_execution: None,
            work_admitted_at: None,
            database_pool: None,
            file_storage: None,
            store: None,
            embedding_provider: None,
            run_start_time: chrono::Utc::now(),
            run_start_instant: std::time::Instant::now(),
            event_publisher: None,
            template_recursion_depth: 0,
            skip_until_branch_end: None,
            skip_remaining_cond_flow: None,
            function_call_depth: 0,
            user_function_depth: 0,
            parallel_depth: 0,
            call_function_depth: 0,
            error_capture_active: false,
            constraint: None,
            exact_check: false,
            constraint_spec_cache: Default::default(),
            tag_cache: Default::default(),
            built_cache: Default::default(),
            pending_proven: None,
            entry_proven: None,
            context_storage: AHashMap::new(),
            secret_keys: AHashSet::new(),
            ctx_default_hashes: AHashSet::new(),
            settings,
            dispatch_cache: AHashMap::new(),
            coercion_param_cache: AHashMap::new(),
            coercion_target_cache: AHashMap::new(),
            overload_set_cache: AHashMap::new(),
            dispatch_tables: Arc::default(),
            overload_choice_cache: AHashMap::new(),
            sorted_key_indices: None,
            jit,
            core_fast_names: AHashMap::new(),
            native_wrappers: Default::default(),
            hof_plan_cache: AHashMap::new(),
            native_core_shadows: std::cell::OnceCell::new(),
            core_name_memo: Default::default(),
            variadic_memo: Default::default(),
            meta_calls_read: Arc::new(AtomicBool::new(false)),
            run_row_memo: Arc::default(),
            zip_directories: Arc::default(),
            moved_read: std::cell::RefCell::new(None),
            field_source: None,
            local_closures: std::cell::RefCell::new((0, AHashMap::new())),
            stored_locals: std::cell::RefCell::new((0, AHashMap::new())),
            local_dispatch: (0, AHashMap::new()),
            failure_state: Arc::default(),
            cancellation_state: Arc::default(),
            stream_publisher: None,
            task_queue: None,
            task_receiver: None,
            external_cancel: None,
            cancel_poll_budget: std::cell::Cell::new(0),
            run_capture: Arc::default(),
            task_id: None,
        }
    }

    /// What the VMs for this VM's `parallel` branches or `pmap` workers start
    /// with. They count as one parallel level deeper and go on counting calls
    /// from this VM's depth, so that recursion through parallel work meets a
    /// limit: `Err` past it.
    pub(crate) fn fork(&self, host_context: Arc<VmHostContext>) -> VmResult<VmFork> {
        let (parallel_depth, call_depth) = self.parallel_branch_depths()?;
        Ok(VmFork {
            program: Arc::clone(&self.program),
            hot_ast: self.hot_ast.clone(),
            function_mapping: Arc::clone(&self.function_mapping),
            core_functions: Arc::clone(&self.core_functions),
            type_implementations: Arc::clone(&self.type_implementations),
            core_variables: Arc::clone(&self.core_variables),
            dispatch_tables: Arc::clone(&self.dispatch_tables),
            settings: self.settings.clone(),
            host_context,
            namespace_variables: Arc::clone(&self.namespace_variables),
            current_namespace: self.current_namespace.clone(),
            parallel_depth,
            call_depth,
        })
    }

    /// Get function mapping (for debugging/introspection)
    pub fn get_function_mapping(&self) -> &IndexMap<String, crate::lang::bytecode::FunctionId> {
        &self.function_mapping
    }

    /// Check if isolation mode is enabled (for multi-tenant environments)
    pub fn is_isolation_enabled(&self) -> bool {
        self.settings.isolation_enabled
    }

    /// Build runtime execution path from current execution context
    /// Format: "run_<run_id>/call_<call_id>/flow_<flow_id>"
    /// Returns None if no execution context is set
    fn build_runtime_path(&self) -> Option<String> {
        let execution_context = self.execution_context.as_ref()?;

        let mut path = format!("run_{}", execution_context.run_id);

        // Add current call context if any
        if let Some(call_ctx) = self.call_stack.last() {
            path.push_str(&format!("/call_{}", call_ctx.call_id));
        }

        // Add current flow context if any
        if let Some(flow_ctx) = self.flow_contexts.last() {
            path.push_str(&format!("/flow_{}", flow_ctx.flow_id));
        }

        Some(path)
    }

    /// Get type implementations (for debugging/introspection)
    pub fn get_type_implementations(&self) -> &IndexMap<(String, String), String> {
        &self.type_implementations
    }

    /// Return the effective JIT configuration for this VM.
    pub fn jit_config(&self) -> &JitConfig {
        &self.jit.config
    }

    /// Return the detected code-memory status for this VM's current platform/runtime.
    pub fn jit_code_memory_status(&self) -> &CodeMemoryStatus {
        &self.jit.code_memory_status
    }

    /// Return a snapshot of per-function JIT profiling for introspection/debugging.
    pub fn jit_function_profile(&self, function_id: FunctionId) -> Option<&JitFunctionProfile> {
        self.jit.function_profile(function_id)
    }

    pub fn jit_has_compiled_function(&self, function_id: FunctionId) -> bool {
        self.jit.has_compiled_function(function_id)
    }

    /// The VM's JIT state, for tests that drive compiled code directly.
    #[cfg(test)]
    pub(crate) fn jit_state_mut(&mut self) -> &mut crate::lang::runtime::jit::JitRuntimeState {
        &mut self.jit
    }

    /// Set the database pool for file storage and other operations
    pub fn set_database_pool(&mut self, pool: Arc<crate::db::DatabasePool>) {
        self.database_pool = Some(pool);
    }

    /// Set the file storage backend
    pub fn set_file_storage(&mut self, storage: Arc<dyn crate::file_storage::FileStorage>) {
        self.file_storage = Some(storage);
    }

    /// Carry canonical execution authority across blocking/syscall task boundaries.
    pub fn get_database_pool(&self) -> Option<Arc<crate::db::DatabasePool>> {
        let pool = self.database_pool.as_ref()?;
        match self
            .execution_context
            .as_ref()
            .and_then(|ctx| Some((ctx.org_id?, ctx.env_id?)))
        {
            Some((org_id, env_id)) => Some(Arc::new(
                pool.with_scope(crate::db::DatabaseScope::Environment { org_id, env_id }),
            )),
            // A coordinator/bootstrap handle must never reach user syscalls
            // when canonical execution authority is incomplete.
            None if matches!(pool.as_ref(), crate::db::DatabasePool::Postgres(_)) => None,
            None => Some(pool.clone()),
        }
    }

    /// Get the file storage backend
    pub fn get_file_storage(&self) -> Option<Arc<dyn crate::file_storage::FileStorage>> {
        self.file_storage.clone()
    }

    /// Set the persistent store backend
    pub fn set_store(&mut self, store: Arc<dyn crate::store::Store>) {
        self.store = Some(store);
    }

    /// Get the persistent store backend
    pub fn get_store(&self) -> Option<Arc<dyn crate::store::Store>> {
        self.store.clone()
    }

    /// Set the embedding provider
    pub fn set_embedding_provider(
        &mut self,
        provider: Arc<dyn crate::store::embedding::EmbeddingProvider>,
    ) {
        self.embedding_provider = Some(provider);
    }

    /// Get the embedding provider
    pub fn get_embedding_provider(
        &self,
    ) -> Option<Arc<dyn crate::store::embedding::EmbeddingProvider>> {
        self.embedding_provider.clone()
    }

    /// Inherit host-provided capabilities when a parallel worker VM is forked
    /// from the parent VM. Parallel branches execute user code in fresh VMs,
    /// but host-backed functions like `send`, `::hot::task/*`, files, stores,
    /// and ctx access must see the same runtime services as the parent run.
    pub(crate) fn host_context_snapshot(&self) -> VmHostContext {
        VmHostContext {
            emitter: self.emitter.clone(),
            execution_context: self.execution_context.clone(),
            database_pool: self.database_pool.clone(),
            file_storage: self.file_storage.clone(),
            store: self.store.clone(),
            embedding_provider: self.embedding_provider.clone(),
            event_publisher: self.event_publisher.clone(),
            stream_publisher: self.stream_publisher.clone(),
            task_queue: self.task_queue.clone(),
            task_receiver: self.task_receiver.clone(),
            external_cancel: self.external_cancel.clone(),
            run_capture: Arc::clone(&self.run_capture),
            task_id: self.task_id,
            context_storage: self.context_storage.clone(),
            secret_keys: self.secret_keys.clone(),
            ctx_default_hashes: self.ctx_default_hashes.clone(),
            run_start_time: self.run_start_time,
            run_start_instant: self.run_start_instant,
            native_core_shadows: self.native_core_shadows(),
            sorted_key_indices: self.sorted_key_indices.as_ref().map(Arc::clone),
            meta_calls_read: Arc::clone(&self.meta_calls_read),
            run_row_memo: Arc::clone(&self.run_row_memo),
            zip_directories: Arc::clone(&self.zip_directories),
        }
    }

    pub(crate) fn inherit_host_context(&mut self, context: &VmHostContext) {
        self.emitter = context.emitter.clone();
        self.execution_context = context.execution_context.clone();
        self.call_trace = CallTrace::Unknown;
        self.database_pool = context.database_pool.clone();
        self.file_storage = context.file_storage.clone();
        self.store = context.store.clone();
        self.embedding_provider = context.embedding_provider.clone();
        self.event_publisher = context.event_publisher.clone();
        self.stream_publisher = context.stream_publisher.clone();
        self.task_queue = context.task_queue.clone();
        self.task_receiver = context.task_receiver.clone();
        self.external_cancel = context.external_cancel.clone();
        self.run_capture = Arc::clone(&context.run_capture);
        self.task_id = context.task_id;
        self.context_storage = context.context_storage.clone();
        self.secret_keys = context.secret_keys.clone();
        self.ctx_default_hashes = context.ctx_default_hashes.clone();
        self.run_start_time = context.run_start_time;
        self.run_start_instant = context.run_start_instant;
        self.meta_calls_read = Arc::clone(&context.meta_calls_read);
        self.run_row_memo = Arc::clone(&context.run_row_memo);
        self.zip_directories = Arc::clone(&context.zip_directories);
        // A worker runs the same program, so it shares what was computed.
        let _ = self
            .native_core_shadows
            .set(Arc::clone(&context.native_core_shadows));
        if self.sorted_key_indices.is_none()
            && let Some(ref indices) = context.sorted_key_indices
        {
            self.sorted_key_indices = Some(Arc::clone(indices));
        }
    }

    /// What this worker VM changed in the run's context since it inherited
    /// `base`. A worker holds its own copy of the context, so the VM that
    /// forked it sees none of this until it applies the changes
    /// ([`Self::apply_context_changes`]).
    pub(crate) fn context_changes_since(&self, base: &VmHostContext) -> VmContextChanges {
        VmContextChanges {
            values: self
                .context_storage
                .iter()
                .filter(|(key, value)| base.context_storage.get(*key) != Some(*value))
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect(),
            secret_keys: self
                .secret_keys
                .difference(&base.secret_keys)
                .cloned()
                .collect(),
            default_hashes: self
                .ctx_default_hashes
                .difference(&base.ctx_default_hashes)
                .copied()
                .collect(),
        }
    }

    /// Take a worker VM's context changes as this VM's own, as if the
    /// worker's code had run here.
    pub(crate) fn apply_context_changes(&mut self, changes: VmContextChanges) {
        self.context_storage.extend(changes.values);
        self.secret_keys.extend(changes.secret_keys);
        self.ctx_default_hashes.extend(changes.default_hashes);
    }

    /// Attach immutable dispatch tables precomputed on [`crate::lang::cache::CachedBytecode`]
    /// so every cached VM avoids re-sorting `function_mapping` keys and
    /// rescanning `NativeCoreShadows` on its first call.
    pub fn attach_cached_dispatch_tables(
        &mut self,
        sorted_key_indices: Arc<Vec<usize>>,
        native_core_shadows: Arc<NativeCoreShadows>,
    ) {
        self.sorted_key_indices = Some(sorted_key_indices);
        let _ = self.native_core_shadows.set(native_core_shadows);
    }

    /// Where bare calls to the core functions every tier runs natively reach
    /// another function (see [`NativeCoreShadows`]).
    pub(crate) fn native_core_shadows(&self) -> Arc<NativeCoreShadows> {
        Arc::clone(self.native_core_shadows_ref())
    }

    fn native_core_shadows_ref(&self) -> &Arc<NativeCoreShadows> {
        self.native_core_shadows
            .get_or_init(|| Arc::new(NativeCoreShadows::new(&self.program, &self.core_functions)))
    }

    /// Insert a variable into `namespace` (see [`insert_into_namespaces`]).
    pub(crate) fn insert_namespace_var(&mut self, namespace: &str, name: String, value: Val) {
        insert_into_namespaces(&mut self.namespace_variables, namespace, name, value);
    }

    /// Get the thread count for parallel execution
    pub fn get_thread_count(&self) -> usize {
        self.settings.thread_count
    }

    /// Get the engine configuration
    pub fn get_conf(&self) -> &Val {
        &self.settings.conf
    }

    /// Get the run start time
    pub fn get_run_start_time(&self) -> chrono::DateTime<chrono::Utc> {
        self.run_start_time
    }

    /// Get a clone of the hot_ast Arc (for parallel execution)
    pub fn get_hot_ast_arc(&self) -> Option<Arc<crate::lang::ast::HotAst>> {
        self.hot_ast.clone()
    }

    /// Get a clone of the function_mapping Arc (for parallel execution)
    pub fn get_function_mapping_arc(
        &self,
    ) -> Arc<IndexMap<String, crate::lang::bytecode::FunctionId>> {
        self.function_mapping.clone()
    }

    /// Get a clone of the core_functions Arc (for parallel execution)
    pub fn get_core_functions_arc(
        &self,
    ) -> Arc<IndexMap<String, crate::lang::bytecode::FunctionId>> {
        self.core_functions.clone()
    }

    /// Get a clone of the type_implementations Arc (for parallel execution)
    pub fn get_type_implementations_arc(&self) -> Arc<IndexMap<(String, String), String>> {
        self.type_implementations.clone()
    }

    /// Get a clone of the core_variables Arc (for parallel execution)
    pub fn get_core_variables_arc(&self) -> Arc<CoreVariableRegistry> {
        self.core_variables.clone()
    }

    /// Store a variable in the current namespace (for parallel execution setup)
    pub fn store_variable_public(&mut self, var_name: &str, value: Val) -> Result<(), VmError> {
        self.store_variable(var_name, value)
    }

    /// Get the type name of a value for type dispatch
    fn get_value_type_name(&self, value: &Val) -> String {
        match value {
            Val::Map(m) => {
                if let Some(type_name) = crate::val::tagged_type_name(m) {
                    // Extract just the type name from the full path
                    if let Some(last_part) = type_name.split('/').next_back() {
                        last_part.to_string()
                    } else {
                        type_name.to_owned()
                    }
                } else {
                    "Map".to_string()
                }
            }
            Val::Str(_) => "Str".to_string(),
            Val::Int(_) => "Int".to_string(),
            Val::Dec(_) => "Dec".to_string(),
            Val::Bool(_) => "Bool".to_string(),
            Val::Vec(_) => "Vec".to_string(),
            Val::Null => "Null".to_string(),
            Val::Box(_) => "Box".to_string(),
            Val::Byte(_) => "Byte".to_string(),
            Val::Bytes(_) => "Bytes".to_string(),
        }
    }

    /// Resolve a type implementation using scope chain (local scope first, then global)
    pub fn resolve_type_implementation(
        &self,
        source_type: &str,
        target_type: &str,
    ) -> Option<String> {
        // First, search in local scopes (from innermost to outermost)
        for scope in self.scope_stack.iter().rev() {
            if let Some(impl_name) = scope.get_local_implementation(source_type, target_type) {
                return Some(impl_name.clone());
            }
        }

        // If not found in local scopes, check global type implementations
        let key = (source_type.to_string(), target_type.to_string());
        if let Some(impl_name) = self.type_implementations.get(&key) {
            return Some(impl_name.clone());
        }

        None
    }

    /// Get current namespace context
    pub fn get_current_namespace(&self) -> &str {
        &self.current_namespace
    }

    /// Set the current namespace (for REPL namespace restoration)
    pub fn set_current_namespace(&mut self, namespace: String) {
        self.current_namespace = namespace;
    }

    /// Restore namespace variables from a previous execution (for REPL state preservation)
    pub fn restore_namespace_variables(
        &mut self,
        state: &indexmap::IndexMap<String, indexmap::IndexMap<String, Val>>,
    ) {
        let owned: NamespaceVars = state
            .iter()
            .map(|(ns, vars)| (ns.clone(), Arc::new(vars.clone())))
            .collect();
        self.namespace_variables = Arc::new(owned);
    }

    /// Execute a range of instructions (for incremental REPL execution)
    /// This executes instructions from `start` (inclusive) to `end` (exclusive)
    pub fn execute_instruction_range(&mut self, start: usize, end: usize) -> VmResult<Val> {
        self.admit_execution()?;
        // Set instruction pointer to start
        self.instruction_pointer = start;

        let mut last_result_register = 0;
        let mut instruction_count = 0;

        tracing::trace!(
            "VM starting instruction range execution [{}, {})",
            start,
            end
        );

        let result = (|| -> VmResult<Val> {
            let program = Arc::clone(&self.program);
            let ext_cancel = self.external_cancel.clone();
            while self.instruction_pointer < end
                && self.instruction_pointer < program.entry_point.len()
            {
                instruction_count += 1;
                // High instruction limit to allow legitimate computation
                // (10 million instructions should handle most workloads)
                if instruction_count > 10_000_000 {
                    return Err(VmError::runtime_with_ip(
                        "Instruction limit reached - too many instructions executed".to_string(),
                        self.instruction_pointer,
                    ));
                }

                if instruction_count & 0x3FF == 0
                    && let Some(ref token) = ext_cancel
                    && token.load(Ordering::Relaxed)
                {
                    return Err(VmError::runtime_with_ip(
                        "Execution cancelled".to_string(),
                        self.instruction_pointer,
                    ));
                }

                let instruction = &program.entry_point[self.instruction_pointer];
                tracing::trace!(
                    "VM executing instruction {}: {:?}",
                    self.instruction_pointer,
                    instruction
                );

                if let Some(dest) = self.get_instruction_dest(instruction) {
                    last_result_register = dest;
                }

                self.execute_instruction(instruction, 0)?;
            }

            Ok(self.get_register(last_result_register)?.clone())
        })();

        tracing::trace!(
            "VM finished instruction range execution, executed {} instructions",
            instruction_count
        );

        result
    }

    /// Evaluate an AST expression with captured scope (for lazy thunks)
    /// This temporarily injects captured namespace variables to preserve lexical scope
    pub fn evaluate_with_captured_scope(
        &mut self,
        expr: &crate::lang::ast::Value,
        captured_namespace: &str,
        captured_namespace_vars: &indexmap::IndexMap<String, crate::val::Val>,
    ) -> Result<crate::val::Val, crate::lang::runtime::vm::VmError> {
        // Save current state
        let saved_namespace = self.current_namespace.clone();
        let saved_namespace_vars = self.namespace_variables.get(captured_namespace).cloned();

        // Temporarily set the captured namespace as current
        self.current_namespace = captured_namespace.to_string();

        // Temporarily inject captured namespace variables
        if !captured_namespace_vars.is_empty() {
            let outer = Arc::make_mut(&mut self.namespace_variables);
            if let Some(ns_arc) = outer.get_mut(captured_namespace) {
                Arc::make_mut(ns_arc).extend(captured_namespace_vars.clone());
            } else {
                outer.insert(
                    captured_namespace.to_string(),
                    Arc::new(captured_namespace_vars.clone()),
                );
            }
        }

        // Evaluate the expression
        let result = self.convert_ast_value_to_runtime_val(expr);

        // Restore original state
        self.current_namespace = saved_namespace;
        let outer = Arc::make_mut(&mut self.namespace_variables);
        match saved_namespace_vars {
            None => {
                outer.shift_remove(captured_namespace);
            }
            Some(vars) => {
                outer.insert(captured_namespace.to_string(), vars);
            }
        }

        result
    }

    /// Get Hot AST for metadata and namespace access
    pub fn get_hot_ast(&self) -> Option<&Arc<crate::lang::ast::HotAst>> {
        self.hot_ast.as_ref()
    }

    /// Set the emitter for variable tracking
    pub fn set_emitter(&mut self, emitter: Arc<dyn crate::lang::emitter::EngineEventEmitter>) {
        self.emitter = Some(emitter);
        self.call_trace = CallTrace::Unknown;
    }

    /// Get the emitter reference
    pub fn get_emitter(&self) -> &Option<Arc<dyn crate::lang::emitter::EngineEventEmitter>> {
        &self.emitter
    }

    /// How calls and inline flows are traced now. They are when an emitter is
    /// attached and the run hasn't turned call tracing off, until the run
    /// passes the emitter's cap. Run lifecycle events only need the emitter.
    fn call_tracing(&mut self) -> CallTracing {
        match &self.call_trace {
            CallTrace::Off => CallTracing::Off,
            CallTrace::Counting(_) => CallTracing::Counting,
            CallTrace::Recording(None) => CallTracing::Recording,
            CallTrace::Recording(Some(cap)) if !cap.is_passed() => CallTracing::Recording,
            CallTrace::Recording(Some(_)) | CallTrace::Unknown => self.update_call_trace(),
        }
    }

    #[cold]
    fn update_call_trace(&mut self) -> CallTracing {
        let cap = match std::mem::replace(&mut self.call_trace, CallTrace::Off) {
            CallTrace::Recording(cap) => Some(cap),
            _ => match (&self.emitter, &self.execution_context) {
                (Some(_), Some(context)) if !context.trace_calls => None,
                (Some(emitter), Some(context)) => Some(emitter.call_cap(context.run_id)),
                (Some(_), None) => Some(None),
                (None, _) => None,
            },
        };
        let (trace, tracing) = match cap {
            None => (CallTrace::Off, CallTracing::Off),
            Some(Some(cap)) if cap.is_passed() => (
                CallTrace::Counting(CallCounter::new(cap)),
                CallTracing::Counting,
            ),
            Some(cap) => (CallTrace::Recording(cap), CallTracing::Recording),
        };
        self.call_trace = trace;
        self.jit.trace_calls(tracing);
        tracing
    }

    /// Count a call the run no longer records.
    fn count_call(&self) {
        if let CallTrace::Counting(counter) = &self.call_trace {
            counter.add_one();
        }
    }

    /// Where compiled code counts the calls it makes to itself, while calls
    /// are counted.
    pub(crate) fn call_counter(&self) -> Option<Arc<AtomicU64>> {
        match &self.call_trace {
            CallTrace::Counting(counter) => Some(counter.count()),
            _ => None,
        }
    }

    /// Compiled code calls the VM from `calls` calls to itself down.
    pub(crate) fn enter_native_calls(&mut self, calls: usize) {
        self.native_calls_open += calls;
    }

    pub(crate) fn leave_native_calls(&mut self, calls: usize) {
        self.native_calls_open -= calls;
    }

    /// Set the stream publisher for real-time stream data delivery
    pub fn set_stream_publisher(&mut self, publisher: Arc<crate::stream::StreamPubSub>) {
        self.stream_publisher = Some(publisher);
    }

    /// Get the stream publisher reference
    pub fn get_stream_publisher(&self) -> Option<Arc<crate::stream::StreamPubSub>> {
        self.stream_publisher.clone()
    }

    /// Set the task queue for enqueuing task requests
    pub fn set_task_queue(
        &mut self,
        queue: Arc<crate::queue::ProcessingQueue<crate::lang::hot::task::TaskRequest>>,
    ) {
        self.task_queue = Some(queue);
    }

    /// Get the task queue
    pub fn get_task_queue(
        &self,
    ) -> Option<Arc<crate::queue::ProcessingQueue<crate::lang::hot::task::TaskRequest>>> {
        self.task_queue.clone()
    }

    /// Set the task receive channel (used by the task worker)
    pub fn set_task_receiver(
        &mut self,
        receiver: Arc<parking_lot::Mutex<tokio::sync::mpsc::Receiver<Val>>>,
    ) {
        self.task_receiver = Some(receiver);
    }

    /// Set an external cancellation token.
    /// When the flag is set to `true`, the VM will stop at the next check point.
    pub fn set_external_cancel(&mut self, token: Arc<AtomicBool>) {
        self.external_cancel = Some(token);
    }

    /// Returns `true` if an external cancellation has been requested (worker
    /// shutdown or run timeout). Host functions that block (e.g. waiting on a
    /// task or a long sleep) should poll this so they release the VM thread
    /// promptly instead of pinning it until a natural deadline.
    pub fn is_cancellation_requested(&self) -> bool {
        self.external_cancel
            .as_ref()
            .map(|flag| flag.load(std::sync::atomic::Ordering::Relaxed))
            .unwrap_or(false)
    }

    /// Returns a clone of the external cancellation token, if one is set. Useful
    /// for blocking host functions that need to poll for cancellation from inside
    /// an async block without holding a borrow on the VM.
    pub fn external_cancel_token(&self) -> Option<Arc<AtomicBool>> {
        self.external_cancel.clone()
    }

    /// The run's own output capture (see `crate::lang::hot::io::RunCapture`).
    pub(crate) fn run_capture(&self) -> &crate::lang::hot::io::RunCapture {
        &self.run_capture
    }

    pub(crate) fn check_execution_cancelled(&self) -> VmResult<()> {
        if self.is_cancellation_requested() {
            return Err(VmError::runtime("Execution cancelled".to_string()));
        }
        self.check_not_cut_off()
    }

    /// `Err` once one of the run's waits was cut short by its deadline or a
    /// cancel (see `RunDeadline`): the program must not go on, or end, with
    /// what it made of the missing answer.
    pub(crate) fn check_not_cut_off(&self) -> VmResult<()> {
        use crate::lang::event::CutOff;
        let cut_off = self
            .execution_context
            .as_ref()
            .and_then(|context| context.deadline_at.as_ref())
            .and_then(|deadline| deadline.cut_off());
        match cut_off {
            None => Ok(()),
            Some(CutOff::Cancelled) => Err(VmError::runtime("Execution cancelled".to_string())),
            Some(CutOff::TimedOut) => Err(VmError::runtime("Execution timed out".to_string())),
        }
    }

    #[inline]
    fn poll_execution_cancelled(&self) -> VmResult<()> {
        let budget = self.cancel_poll_budget.get();
        if budget == 0 {
            self.cancel_poll_budget.set(1023);
            self.check_execution_cancelled()
        } else {
            self.cancel_poll_budget.set(budget - 1);
            Ok(())
        }
    }

    /// Whether the native `name` is a scalar or collection operation, which
    /// needs no I/O context.
    fn is_memory_native(name: &str) -> bool {
        [
            "::hot::coll/",
            "::hot::math/",
            "::hot::num/",
            "::hot::str/",
            "::hot::type/",
            "::hot::bool/",
        ]
        .iter()
        .any(|prefix| name.starts_with(prefix))
    }

    fn guard_native(
        &self,
        name: &str,
        args: &[Val],
    ) -> VmResult<Option<crate::lang::hot::native_io::Scope>> {
        self.poll_execution_cancelled()?;
        // Iterators can perform I/O when consumed by an otherwise pure
        // collection native.
        let iterator = args.iter().any(|arg| matches!(arg, Val::Box(_)));
        if !Self::is_memory_native(name) || iterator {
            // Check immediately before an operation that can perform I/O or
            // durable work, even between the periodic CPU polls.
            self.check_execution_cancelled()?;
            Ok(Some(crate::lang::hot::native_io::Scope::enter(self)))
        } else {
            Ok(None)
        }
    }

    /// Set the task ID for checkpoint/restore support.
    pub fn set_task_id(&mut self, task_id: uuid::Uuid) {
        self.task_id = Some(task_id);
    }

    /// Get the task ID (set when running inside a task worker).
    pub fn get_task_id(&self) -> Option<uuid::Uuid> {
        self.task_id
    }

    /// Get the task receive channel
    pub fn get_task_receiver(
        &self,
    ) -> Option<Arc<parking_lot::Mutex<tokio::sync::mpsc::Receiver<Val>>>> {
        self.task_receiver.clone()
    }

    /// Set the execution context for emitter events
    pub fn set_execution_context(
        &mut self,
        execution_context: crate::lang::event::ExecutionContext,
    ) {
        self.execution_context = Some(execution_context);
        self.call_trace = CallTrace::Unknown;
    }

    /// Sync secret_keys from VM to execution_context for database masking
    pub fn sync_secret_keys_to_execution_context(&mut self) {
        if let Some(ref mut ctx) = self.execution_context {
            tracing::trace!(
                "sync_secret_keys_to_execution_context: syncing {} secret keys: {:?}",
                self.secret_keys.len(),
                self.secret_keys
            );
            ctx.secret_keys = self.secret_keys.clone();
        } else {
            tracing::trace!(
                "sync_secret_keys_to_execution_context: no execution_context to sync to"
            );
        }
    }

    /// Register a secret value with this run's context, which shares it with
    /// every record of the run. Without a context, nothing is recorded.
    pub fn register_secret_value(&mut self, value: &Val) {
        if let Some(ctx) = &self.execution_context {
            ctx.secret_values.register(value);
        }
    }

    /// Register a key given to a native.
    pub fn register_secret_key(&mut self, key: &Val) {
        if let Some(ctx) = &self.execution_context {
            ctx.secret_values.register_key(key);
        }
    }

    /// Register a credential a native has just made.
    pub fn register_minted_secret(&mut self, value: &Val) {
        if let Some(ctx) = &self.execution_context {
            ctx.secret_values.register_minted(value);
        }
    }

    /// Like [`Self::register_secret_value`], for a value masked only where it
    /// is the whole value.
    pub fn register_secret_value_exact(&mut self, value: &Val) {
        if let Some(ctx) = &self.execution_context {
            ctx.secret_values.register_exact(value);
        }
    }

    /// Fill context keys the run didn't set from their declared defaults.
    pub fn apply_ctx_defaults(&mut self, defaults: impl IntoIterator<Item = (String, Val)>) {
        for (key, default_val) in defaults {
            if !self.context_storage.contains_key(&key) {
                self.ctx_default_hashes
                    .insert(crate::lang::masking::value_hash(&default_val));
                self.context_storage.insert(key, default_val);
            }
        }
    }

    /// Set the event publisher for user-defined events
    pub fn set_event_publisher(
        &mut self,
        event_publisher: Arc<dyn crate::lang::event::EventPublisher>,
    ) {
        self.event_publisher = Some(event_publisher);
    }

    /// Get the event publisher for the VM
    pub fn get_event_publisher(&self) -> &Option<Arc<dyn crate::lang::event::EventPublisher>> {
        &self.event_publisher
    }

    /// Get the execution context for the VM
    pub fn get_execution_context(&self) -> &Option<crate::lang::event::ExecutionContext> {
        &self.execution_context
    }

    /// The memo that keeps this run's row from being inserted more than once.
    pub fn run_row_memo(&self) -> &Arc<crate::db::run::RunRowMemo> {
        &self.run_row_memo
    }

    pub(crate) fn zip_directories(&self) -> &Arc<crate::lang::hot::zip::Directories> {
        &self.zip_directories
    }

    /// Execute a list of additional instructions on the already-initialized VM (for cached bytecode + eval code)
    pub fn execute_instruction_list(&mut self, instructions: &[Instruction]) -> VmResult<Val> {
        self.admit_execution()?;
        let mut last_result_register = 0;

        for instruction in instructions.iter() {
            self.execute_instruction(instruction, 0)?;

            // Track which register holds the result (for Return instructions)
            if let Instruction::Return { value } = instruction {
                last_result_register = *value;
            }
        }

        // Return the value from the last result register
        let reg_idx = self.register_base + last_result_register as usize;
        if reg_idx < self.registers.len() {
            Ok(self.registers[reg_idx].clone())
        } else {
            Ok(Val::Null)
        }
    }

    /// Refuse to create durable work (tasks, events, schedules) in an
    /// environment that has stopped admitting it, such as one suspended while
    /// this run executes: held work would only retry until reactivation. A
    /// confirmation holds for a few seconds so tight loops don't query each time.
    pub(crate) fn require_work_admission(&mut self) -> Result<(), String> {
        const RECHECK_AFTER: std::time::Duration = std::time::Duration::from_secs(10);
        if self
            .work_admitted_at
            .is_some_and(|at| at.elapsed() < RECHECK_AFTER)
        {
            return Ok(());
        }
        let Some(pool) = self.database_pool.clone() else {
            return Ok(());
        };
        let Some(env_id) = self.execution_context.as_ref().and_then(|ctx| ctx.env_id) else {
            // Like run admission, only PostgreSQL requires a canonical scope.
            return if matches!(pool.as_ref(), crate::db::DatabasePool::Postgres(_)) {
                Err("Work creation requires an execution environment".into())
            } else {
                Ok(())
            };
        };
        match crate::lang::hot::native_io::block_on_parked(async {
            tokio::time::timeout(
                std::time::Duration::from_secs(5),
                crate::db::Org::is_environment_admitted(&pool, &env_id),
            )
            .await
        }) {
            Ok(Ok(true)) => {
                self.work_admitted_at = Some(std::time::Instant::now());
                Ok(())
            }
            Ok(Ok(false)) => Err("Environment is not admitting new work".into()),
            Ok(Err(error)) => Err(format!("Cannot check work admission: {error}")),
            Err(_) => Err("Work admission lookup timed out".into()),
        }
    }

    /// Admit a host execution before any customer bytecode or run:start side
    /// effect. VM hosts execute on blocking threads, like async storage syscalls.
    /// The durable ledger makes independent VM instances/retries idempotent.
    pub(crate) fn admit_execution(&mut self) -> VmResult<()> {
        let Some(pool) = self.database_pool.as_ref() else {
            return Ok(());
        };
        let Some(context) = self.execution_context.as_ref() else {
            return if matches!(pool.as_ref(), crate::db::DatabasePool::Postgres(_)) {
                Err(VmError::runtime(
                    "[run-admission] Missing canonical execution scope".into(),
                ))
            } else {
                Ok(())
            };
        };
        let (Some(org_id), Some(env_id)) = (context.org_id, context.env_id) else {
            return if matches!(pool.as_ref(), crate::db::DatabasePool::Postgres(_)) {
                Err(VmError::runtime(
                    "[run-admission] Missing canonical org/environment".into(),
                ))
            } else {
                Ok(())
            };
        };
        let run_id = context.run_id;
        if self.admitted_execution == Some((org_id, env_id, run_id)) {
            return Ok(());
        }
        let db = pool.with_scope(crate::db::DatabaseScope::Environment { org_id, env_id });
        let _handle = tokio::runtime::Handle::try_current().map_err(|_| {
            VmError::runtime("[run-admission] Database execution requires a runtime".into())
        })?;
        if current_pre_admitted_execution() == Some((org_id, env_id, run_id)) {
            // A preceding handler or task setup may have taken long enough
            // for the environment, its org or its billing root to be suspended.
            let owner =
                crate::lang::hot::native_io::block_on_parked(crate::db::Org::resolve_admitted_env(
                    &db,
                    &env_id,
                    crate::db::BootstrapOperation::Membership,
                ))
                .map_err(|error| VmError::runtime(format!("[run-admission] {error}")))?;
            match owner {
                Some(info) if info.org_id == org_id && info.admitted => {
                    self.admitted_execution = Some((org_id, env_id, run_id));
                    return Ok(());
                }
                Some(info) if info.org_id == org_id => {
                    return Err(VmError::runtime(
                        "[run-admission] Environment or account is not admitting runs".into(),
                    ));
                }
                _ => {
                    return Err(VmError::runtime(
                        "[run-quota] Environment scope mismatch or environment not found".into(),
                    ));
                }
            }
        }
        crate::lang::hot::native_io::block_on_parked(crate::db::Run::admit_execution(
            &db, &org_id, &env_id, &run_id,
        ))
        .map_err(|error| match error {
            // Deferred admission keeps the work pending; any other refusal
            // (an exhausted account limit) fails like a handler error.
            crate::db::run::RunError::Suspended(_) | crate::db::run::RunError::Database(_) => {
                VmError::runtime(format!("[run-admission] {error}"))
            }
            _ => VmError::runtime(format!("[run-quota] {error}")),
        })?;
        self.admitted_execution = Some((org_id, env_id, run_id));
        Ok(())
    }

    pub fn execute(&mut self) -> VmResult<Val> {
        self.admit_execution()?;
        let mut last_result_register = 0;
        let mut instruction_count = 0;
        tracing::trace!(
            "VM starting execution with {} instructions",
            self.program.entry_point.len()
        );

        // Emit run:start event if emitter and execution context are configured
        tracing::debug!(
            "VM: emitter={}, execution_context={}",
            if self.emitter.is_some() {
                "Some"
            } else {
                "None"
            },
            if self.execution_context.is_some() {
                "Some"
            } else {
                "None"
            }
        );
        if let (Some(emitter), Some(execution_context)) = (&self.emitter, &self.execution_context) {
            tracing::info!(
                "VM: Emitting run:start for run_id={}, event_id={:?}",
                execution_context.run_id,
                execution_context.event_id
            );
            let start_event = crate::lang::emitter::EngineEvent::run_start(execution_context);
            emitter.emit(start_event);
        } else {
            tracing::trace!(
                "VM: NOT emitting run:start - emitter={}, execution_context={}",
                if self.emitter.is_some() {
                    "Some"
                } else {
                    "None"
                },
                if self.execution_context.is_some() {
                    "Some"
                } else {
                    "None"
                }
            );
        }

        // Reset instrumentation at the start of a run
        self.peak_registers_len = self.registers.len();
        self.peak_namespace_var_count = self.namespace_variables.values().map(|ns| ns.len()).sum();

        // Execute instructions and capture the result or error
        // Arc::clone avoids cloning every instruction on every tick of the main loop.
        // The local `program` is not part of `self`, so borrowing instructions from it
        // does not conflict with `&mut self` calls.
        let execution_result = (|| -> VmResult<Val> {
            let program = Arc::clone(&self.program);
            let ext_cancel = self.external_cancel.clone();
            while self.instruction_pointer < program.entry_point.len() {
                instruction_count += 1;
                // High instruction limit to allow legitimate computation
                // (10 million instructions should handle most workloads)
                if instruction_count > 10_000_000 {
                    tracing::warn!(
                        "VM instruction limit reached after {} instructions at IP {}",
                        instruction_count,
                        self.instruction_pointer
                    );
                    tracing::trace!(
                        "Current instruction: {:?}",
                        program.entry_point.get(self.instruction_pointer)
                    );
                    return Err(VmError::runtime_with_ip(
                        "Instruction limit reached - too many instructions executed".to_string(),
                        self.instruction_pointer,
                    ));
                }

                // Check external cancellation every 1024 instructions (Relaxed load is ~free)
                if instruction_count & 0x3FF == 0
                    && let Some(ref token) = ext_cancel
                    && token.load(Ordering::Relaxed)
                {
                    return Err(VmError::runtime_with_ip(
                        "Execution cancelled".to_string(),
                        self.instruction_pointer,
                    ));
                }

                let instruction = &program.entry_point[self.instruction_pointer];
                tracing::trace!(
                    "VM executing instruction {}: {:?}",
                    self.instruction_pointer,
                    instruction
                );

                if let Some(dest) = self.get_instruction_dest(instruction) {
                    last_result_register = dest;
                }

                self.execute_instruction(instruction, 0)?;
            }

            self.get_register(last_result_register).cloned()
        })();

        // Emit appropriate run event (stop, fail, or cancel) before returning
        match &execution_result {
            Ok(result_val) => {
                // Check if VM has failed or cancelled (e.g., via fail()/cancel() functions) even though execution returned Ok
                // This happens because HotResult::Err from hotlib functions gets wrapped in Ok(Result{err: ...})
                if let Some(failure_state) = self.get_failure() {
                    if let (Some(emitter), Some(execution_context)) =
                        (&self.emitter, &self.execution_context)
                    {
                        let failure = if is_terminal_payload(&failure_state.data) {
                            failure_state.data
                        } else {
                            crate::val!({
                                "msg": failure_state.msg,
                                "err": failure_state.data
                            })
                        };
                        let event =
                            crate::lang::emitter::EngineEvent::run_fail(execution_context, failure);
                        emitter.emit(event);
                    }
                } else if self.has_cancelled() {
                    if let (Some(cancellation_state), Some(emitter), Some(execution_context)) = (
                        self.get_cancellation(),
                        &self.emitter,
                        &self.execution_context,
                    ) {
                        let event = crate::lang::emitter::EngineEvent::run_cancel(
                            execution_context,
                            cancellation_state.data,
                        );
                        emitter.emit(event);
                    }
                } else if result_val.is_err() {
                    // Result is a Result.Err type. Terminal payloads preserve
                    // their explicit status; all other Err payloads become
                    // unhandled domain errors.
                    if let (Some(emitter), Some(execution_context)) =
                        (&self.emitter, &self.execution_context)
                    {
                        // Extract the error value from Result.Err
                        let emitted_cancel = if let Some(err_val) = result_val.unwrap_err()
                            && is_cancellation_payload(err_val)
                        {
                            let event = crate::lang::emitter::EngineEvent::run_cancel(
                                execution_context,
                                err_val.clone(),
                            );
                            emitter.emit(event);
                            tracing::trace!(
                                "VM: Execution returned Result.Err(Cancellation) - emitting run:cancel event"
                            );
                            true
                        } else {
                            false
                        };

                        if !emitted_cancel {
                            let failure = if let Some(err_val) = result_val.unwrap_err() {
                                if is_terminal_payload(err_val) {
                                    err_val.clone()
                                // Check if err_val already has terminal Failure structure
                                } else if let Val::Map(m) = err_val {
                                    if m.contains_key(&Val::from("msg"))
                                        || m.contains_key(&Val::from("err"))
                                    {
                                        err_val.clone()
                                    } else {
                                        // Wrap in failure format
                                        crate::val!({
                                            "msg": format!("{}", err_val),
                                            "err": err_val.clone()
                                        })
                                    }
                                } else {
                                    crate::val!({
                                        "msg": format!("{}", err_val),
                                        "err": err_val.clone()
                                    })
                                }
                            } else {
                                crate::val!({
                                    "msg": "Unknown error",
                                    "err": result_val.clone()
                                })
                            };
                            let event = crate::lang::emitter::EngineEvent::run_fail(
                                execution_context,
                                failure,
                            );
                            emitter.emit(event);
                            tracing::trace!(
                                "VM: Execution returned Result.Err - emitting run:fail event"
                            );
                        }
                    }
                } else if result_val.is_cancelled() {
                    // Result is a Cancellation type - emit run:cancel event
                    // This handles cases where a Cancellation was returned without calling cancel()
                    if let (Some(emitter), Some(execution_context)) =
                        (&self.emitter, &self.execution_context)
                    {
                        let event = crate::lang::emitter::EngineEvent::run_cancel(
                            execution_context,
                            result_val.clone(),
                        );
                        emitter.emit(event);
                        tracing::trace!(
                            "VM: Execution returned Cancellation - emitting run:cancel event"
                        );
                    }
                } else {
                    // Success: emit run:stop event with result
                    if let (Some(emitter), Some(execution_context)) =
                        (&self.emitter, &self.execution_context)
                    {
                        // Unwrap ::hot::type/Result.Ok if present - extract the $val value
                        // since run status already indicates success
                        let unwrapped_result = if result_val.is_ok() {
                            result_val
                                .unwrap_ok()
                                .cloned()
                                .unwrap_or_else(|| result_val.clone())
                        } else {
                            result_val.clone()
                        };
                        let stop_event = crate::lang::emitter::EngineEvent::run_stop(
                            execution_context,
                            unwrapped_result,
                        );
                        emitter.emit(stop_event);
                    }
                }
            }
            Err(e) => {
                if let Some(failure_state) = self.get_failure() {
                    if let (Some(emitter), Some(execution_context)) =
                        (&self.emitter, &self.execution_context)
                    {
                        let failure = if is_terminal_payload(&failure_state.data) {
                            failure_state.data
                        } else {
                            crate::val!({
                                "msg": failure_state.msg,
                                "err": failure_state.data
                            })
                        };
                        let event =
                            crate::lang::emitter::EngineEvent::run_fail(execution_context, failure);
                        emitter.emit(event);
                    }
                } else if self.has_cancelled() {
                    if let (Some(cancellation_state), Some(emitter), Some(execution_context)) = (
                        self.get_cancellation(),
                        &self.emitter,
                        &self.execution_context,
                    ) {
                        let event = crate::lang::emitter::EngineEvent::run_cancel(
                            execution_context,
                            cancellation_state.data,
                        );
                        emitter.emit(event);
                    }
                } else if let (Some(emitter), Some(execution_context)) =
                    (&self.emitter, &self.execution_context)
                {
                    let failure = crate::val!({
                        "msg": e.to_string(),
                        "err": crate::val!({"error": e.to_string()})
                    });
                    let event =
                        crate::lang::emitter::EngineEvent::run_fail(execution_context, failure);
                    emitter.emit(event);
                }
            }
        }

        // Truncate registers to initial capacity to avoid accumulation across runs
        if self.registers.len() > self.initial_register_capacity {
            self.registers.truncate(self.initial_register_capacity);
        }
        // Log instrumentation snapshot at end of run
        let total_ns_vars: usize = self.namespace_variables.values().map(|ns| ns.len()).sum();
        if total_ns_vars > self.peak_namespace_var_count {
            self.peak_namespace_var_count = total_ns_vars;
        }
        tracing::trace!(
            peak_registers = self.peak_registers_len,
            current_registers = self.registers.len(),
            peak_namespace_vars = self.peak_namespace_var_count,
            current_namespace_vars = total_ns_vars,
            "VM instrumentation: resource usage snapshot"
        );

        execution_result
    }

    /// Initialize module state from a precomputed [`super::static_init::StaticInitPlan`].
    ///
    /// Applies pre-evaluated pure static namespace bindings in bulk and executes
    /// only the remaining dynamic ranges of `program.entry_point` against the
    /// live VM (preserving exact IPs, cancellation polling, instruction limits,
    /// and namespace-visibility ordering).
    pub fn execute_static_init_plan(
        &mut self,
        plan: &super::static_init::StaticInitPlan,
    ) -> VmResult<()> {
        self.admit_execution()?;
        self.peak_registers_len = self.registers.len();
        self.peak_namespace_var_count = self.namespace_variables.values().map(|ns| ns.len()).sum();

        let program = Arc::clone(&self.program);
        let ext_cancel = self.external_cancel.clone();
        let mut instruction_count: usize = 0;

        let result = (|| -> VmResult<()> {
            for step in &plan.steps {
                match step {
                    super::static_init::StaticInitStep::ApplyStatic {
                        namespace_variables,
                        current_namespace,
                        replace_all,
                        instruction_count: static_count,
                    } => {
                        instruction_count += *static_count;
                        if instruction_count > 10_000_000 {
                            return Err(VmError::runtime_with_ip(
                                "Instruction limit reached - too many instructions executed"
                                    .to_string(),
                                self.instruction_pointer,
                            ));
                        }
                        if *replace_all {
                            self.namespace_variables = Arc::clone(namespace_variables);
                        } else {
                            let target_all = Arc::make_mut(&mut self.namespace_variables);
                            for (ns, vars) in namespace_variables.iter() {
                                if let Some(existing) = target_all.get_mut(ns) {
                                    let existing_map = Arc::make_mut(existing);
                                    for (k, v) in vars.iter() {
                                        existing_map.insert(k.clone(), v.clone());
                                    }
                                } else {
                                    target_all.insert(ns.clone(), Arc::clone(vars));
                                }
                            }
                        }
                        self.current_namespace = current_namespace.clone();
                    }
                    super::static_init::StaticInitStep::ExecuteDynamic(range) => {
                        self.instruction_pointer = range.start;
                        while self.instruction_pointer < range.end {
                            instruction_count += 1;
                            if instruction_count > 10_000_000 {
                                return Err(VmError::runtime_with_ip(
                                    "Instruction limit reached - too many instructions executed"
                                        .to_string(),
                                    self.instruction_pointer,
                                ));
                            }
                            if instruction_count & 0x3FF == 0
                                && let Some(ref token) = ext_cancel
                                && token.load(Ordering::Relaxed)
                            {
                                return Err(VmError::runtime_with_ip(
                                    "Execution cancelled".to_string(),
                                    self.instruction_pointer,
                                ));
                            }
                            let instruction = &program.entry_point[self.instruction_pointer];
                            self.execute_instruction(instruction, 0)?;
                        }
                    }
                }
            }
            Ok(())
        })();

        if self.registers.len() > self.initial_register_capacity {
            self.registers.truncate(self.initial_register_capacity);
        }
        let total_ns_vars: usize = self.namespace_variables.values().map(|ns| ns.len()).sum();
        if total_ns_vars > self.peak_namespace_var_count {
            self.peak_namespace_var_count = total_ns_vars;
        }
        result
    }

    /// Run one instruction. `moves` is its entry in the plan of the body it
    /// belongs to (`lang::moves`): the operands it is the last to read, which
    /// it may move instead of copy. Zero, as for code outside a function or
    /// lambda body, moves nothing.
    fn execute_instruction(&mut self, instruction: &Instruction, moves: u8) -> VmResult<()> {
        // The containing main/function/lambda loop owns periodic polling.
        tracing::trace!(
            "VM: Executing instruction at {}: {:?}",
            self.instruction_pointer,
            instruction
        );

        // Check if we're skipping instructions until we reach a specific CondBranchEnd
        // The skip is tied to a specific flow context depth to prevent cross-flow interference
        if let Some((skip_branch_id, skip_flow_depth)) = &self.skip_until_branch_end {
            let current_depth = self.flow_contexts.len();
            // Only skip if we're still in the same flow context (same depth)
            // If we've exited to a lower depth, the skip was for a nested flow and should be cleared
            if current_depth < *skip_flow_depth {
                // We've exited the flow that set the skip - clear it
                tracing::trace!(
                    "VM: Clearing skip flag - exited flow (current_depth={}, skip_depth={})",
                    current_depth,
                    skip_flow_depth
                );
                self.skip_until_branch_end = None;
            } else if current_depth == *skip_flow_depth {
                // We're in the same flow - apply skip logic
                match instruction {
                    Instruction::CondBranchEnd { branch_name, .. } => {
                        if branch_name == skip_branch_id {
                            // We've reached the end of the branch we were skipping
                            tracing::trace!(
                                "VM: Reached end of skipped branch (id={})",
                                branch_name
                            );
                            self.skip_until_branch_end = None;
                            self.instruction_pointer += 1;
                            return Ok(());
                        }
                    }
                    _ => {
                        // Skip this instruction
                        tracing::trace!(
                            "VM: Skipping instruction (waiting for CondBranchEnd id={}, depth={})",
                            skip_branch_id,
                            skip_flow_depth
                        );
                        self.instruction_pointer += 1;
                        return Ok(());
                    }
                }
            }
            // If current_depth > skip_flow_depth, we're in a nested flow - don't skip
            // This allows nested flows to execute normally
        }

        // Check if we're skipping all remaining branches in a cond/match flow.
        // This skips condition evaluation code AND branch bodies until the EndFlow
        // for the current cond/match flow, using a nesting counter for nested flows.
        if let Some(nested_depth) = self.skip_remaining_cond_flow {
            match instruction {
                Instruction::BeginFlow { .. } => {
                    // Entering a nested flow - increment counter
                    self.skip_remaining_cond_flow = Some(nested_depth + 1);
                    self.instruction_pointer += 1;
                    return Ok(());
                }
                Instruction::EndFlow { .. } => {
                    if nested_depth > 0 {
                        // Leaving a nested flow - decrement counter
                        self.skip_remaining_cond_flow = Some(nested_depth - 1);
                        self.instruction_pointer += 1;
                        return Ok(());
                    } else {
                        // This is our target EndFlow - stop skipping and execute it
                        self.skip_remaining_cond_flow = None;
                        // Fall through to normal instruction execution
                    }
                }
                _ => {
                    // Skip this instruction
                    self.instruction_pointer += 1;
                    return Ok(());
                }
            }
        }

        match instruction {
            Instruction::LoadConst { dest, constant } => {
                let dest = *dest;
                let constant = *constant;
                let value = self.load_constant(constant)?;

                // The constant after a parallel flow's BeginFlow holds its
                // dependency levels.
                if let Some(parallel_ctx) = self
                    .flow_contexts
                    .last_mut()
                    .and_then(|flow| flow.parallel.as_deref_mut())
                    && !parallel_ctx.metadata_captured
                {
                    // Extract dependency levels from the constant value
                    if let Val::Vec(levels_vec) = &value {
                        let mut dependency_levels = Vec::new();
                        for level_val in levels_vec.iter() {
                            if let Val::Vec(var_names_vec) = level_val {
                                let var_names: Vec<String> = var_names_vec
                                    .iter()
                                    .filter_map(|v| {
                                        if let Val::Str(s) = v {
                                            Some((**s).to_owned())
                                        } else {
                                            None
                                        }
                                    })
                                    .collect();
                                dependency_levels.push(var_names);
                            }
                        }

                        parallel_ctx.dependency_levels = dependency_levels;
                        parallel_ctx.metadata_captured = true;

                        tracing::trace!(
                            "VM: Captured parallel flow dependency metadata: {} levels",
                            parallel_ctx.dependency_levels.len()
                        );
                    }
                }

                // If this is a lambda value, capture the closure variables NOW (at creation time)
                // rather than waiting until execution time.
                // EXCEPTION: If we're inside a parallel flow context, skip variable capture
                // so that thunks can capture variables from previous dependency levels at execution time.
                let in_parallel_flow = self.in_parallel_flow();

                let value = if let Val::Box(ref boxed) = value {
                    if let Some(lambda_info) = boxed
                        .as_any()
                        .downcast_ref::<crate::lang::bytecode::LambdaInfo>()
                    {
                        // Clone and populate the closure environment
                        let mut captured_lambda = lambda_info.clone();
                        captured_lambda.closure_env.clear();
                        captured_lambda.defining_frame = self.current_frame_link();

                        for var_name in &captured_lambda.code().capture_vars {
                            // In parallel flow context, skip variable capture - defer to execution time
                            // This allows thunks to see computed_vars from previous dependency levels
                            if in_parallel_flow {
                                tracing::trace!(
                                    "VM: Deferring capture of '{}' in parallel flow context",
                                    var_name
                                );
                                // Only capture function references, not variables.
                                // A local can have a core function's name.
                                if self.lookup_in_current_call(var_name).is_some() {
                                    continue;
                                }
                                if let Some(core_fn_name) = self.lookup_core_function_name(var_name)
                                {
                                    let fn_ref =
                                        crate::lang::runtime::function_ref::FunctionRef::new(
                                            core_fn_name.clone(),
                                        );
                                    captured_lambda
                                        .closure_env
                                        .insert(var_name.clone(), Val::Box(Box::new(fn_ref)));
                                    tracing::trace!(
                                        "VM: Captured '{}' as core function reference in parallel context",
                                        var_name
                                    );
                                } else if let Some(function_id) =
                                    self.find_best_function_overload(var_name, &[])
                                    && let Some(fn_info) =
                                        self.program.functions.get(function_id as usize)
                                {
                                    let fn_ref =
                                        crate::lang::runtime::function_ref::FunctionRef::new(
                                            fn_info.name.clone(),
                                        );
                                    captured_lambda
                                        .closure_env
                                        .insert(var_name.clone(), Val::Box(Box::new(fn_ref)));
                                    tracing::trace!(
                                        "VM: Captured '{}' as function reference in parallel context",
                                        var_name
                                    );
                                }
                                // Variable capture is deferred - will happen at execution time
                                continue;
                            }

                            // Normal (non-parallel) capture path
                            // Try to capture from current lexical scope
                            if let Ok(var_value) = self.lookup_variable(var_name) {
                                captured_lambda
                                    .closure_env
                                    .insert(var_name.clone(), var_value);
                                tracing::trace!(
                                    "VM: Captured '{}' at lambda creation time",
                                    var_name
                                );
                            } else if let Ok(var_value) = self.unified_variable_lookup(var_name) {
                                // Fall back to unified lookup
                                captured_lambda
                                    .closure_env
                                    .insert(var_name.clone(), var_value);
                                tracing::trace!(
                                    "VM: Captured '{}' at lambda creation time (unified)",
                                    var_name
                                );
                            } else if let Some(own_closure) = self.running_closure(var_name) {
                                // The function this lambda is created in,
                                // whose definer has returned: the lambda
                                // keeps the closure the running call has.
                                captured_lambda
                                    .closure_env
                                    .insert(var_name.clone(), own_closure);
                            } else if let Some(core_fn_name) =
                                self.lookup_core_function_name(var_name)
                            {
                                // If it's a core function, capture as a function reference
                                let fn_ref = crate::lang::runtime::function_ref::FunctionRef::new(
                                    core_fn_name.clone(),
                                );
                                captured_lambda
                                    .closure_env
                                    .insert(var_name.clone(), Val::Box(Box::new(fn_ref)));
                                if var_name == "concat" {
                                    tracing::info!(
                                        "VM: Captured 'concat' as core function reference '{}' at lambda creation time",
                                        core_fn_name
                                    );
                                } else {
                                    tracing::trace!(
                                        "VM: Captured '{}' as core function reference at lambda creation time",
                                        var_name
                                    );
                                }
                            } else if let Some(function_id) =
                                self.find_best_function_overload(var_name, &[])
                                && !self.program.local_functions.contains(&function_id)
                            {
                                // If it's any other non-local user function, capture as a function reference
                                if let Some(fn_info) =
                                    self.program.functions.get(function_id as usize)
                                {
                                    let fn_ref =
                                        crate::lang::runtime::function_ref::FunctionRef::new(
                                            fn_info.name.clone(),
                                        );
                                    captured_lambda
                                        .closure_env
                                        .insert(var_name.clone(), Val::Box(Box::new(fn_ref)));
                                    tracing::trace!(
                                        "VM: Captured '{}' as function reference at lambda creation time",
                                        var_name
                                    );
                                }
                            } else if var_name == "concat" {
                                // Special debug for concat
                                tracing::error!(
                                    "VM: FAILED to capture 'concat' at lambda creation time! \
                                     core_functions.len()={}, lookup_core_function_name returned None. \
                                     Lambda defined in namespace='{}', capture_vars={:?}",
                                    self.core_functions.len(),
                                    lambda_info.defining_namespace,
                                    captured_lambda.capture_vars
                                );
                                // List ALL entries in core_functions to debug
                                for (cf_name, cf_id) in self.core_functions.iter() {
                                    if cf_name.contains("concat") {
                                        tracing::error!(
                                            "  core_functions contains: {} -> {}",
                                            cf_name,
                                            cf_id
                                        );
                                    }
                                }
                                // If empty, say so
                                if self.core_functions.is_empty() {
                                    tracing::error!("  core_functions IS EMPTY!");
                                }
                            }
                            // If variable not found, leave it out - will error at execution time
                        }
                        // A parallel flow's thunks take their captures when
                        // they run: one lacks a declaration if the name is
                        // unbound here.
                        if !in_parallel_flow {
                            self.join_family(&mut captured_lambda);
                        } else if captured_lambda.capture_vars.iter().any(|name| {
                            crate::lang::compiler::local_names::is_local_name(name)
                                && self.lookup_in_current_call(name).is_none()
                        }) {
                            captured_lambda.family = self.call_family();
                        }

                        Val::Box(Box::new(captured_lambda))
                    } else {
                        value
                    }
                } else {
                    value
                };

                self.set_register(dest, value)?;
                self.instruction_pointer += 1;
            }

            Instruction::LoadFunctionRef {
                dest,
                function_name,
            } => {
                let dest = *dest;
                let function_name = *function_name;
                use crate::lang::runtime::function_ref::function_ref;
                let fn_name_str = self.get_string_constant(function_name)?;
                let fn_ref = function_ref((*fn_name_str).to_owned());
                self.set_register(dest, fn_ref)?;
                self.instruction_pointer += 1;
            }

            Instruction::LoadTypeRef { dest, type_ref } => {
                let dest = *dest;
                let type_ref = *type_ref;
                // Load a TypeRef constant (for variant union types)
                let val = self.load_constant(type_ref)?;
                self.set_register(dest, val)?;
                self.instruction_pointer += 1;
            }

            Instruction::CondBranch { condition, target } => {
                let condition = *condition;
                let target = *target;
                // Legacy conditional branch - for backward compatibility
                let condition_val = self.get_register(condition)?;
                let is_truthy = self.is_truthy(condition_val);

                if is_truthy {
                    // Jump to target
                    self.instruction_pointer = (self.instruction_pointer as i32 + target) as usize;
                } else {
                    // Continue to next instruction
                    self.instruction_pointer += 1;
                }
            }

            Instruction::CondBranchStart {
                branch_name,
                condition,
                skip_target: _,
            } => {
                let branch_name = *branch_name;
                let condition = *condition;
                // Check for cond short-circuiting: if a branch has already executed, skip all remaining branches
                let should_skip_due_to_short_circuit =
                    if let Some(flow_context) = self.flow_contexts.last() {
                        // NOTE: Parallel execution for CondAll would require architectural changes:
                        // The current bytecode structure executes branch bodies inline (sequentially).
                        // To parallelize, we would need to:
                        // 1. Compiler: emit branch bodies as separate function-like units
                        // 2. VM: collect truthy branch IDs during first pass
                        // 3. VM: execute branch bodies in parallel (similar to pmap)
                        // This is a significant refactoring that changes how conditional flows compile.
                        // Current sequential execution is correct and respects all conditions.
                        matches!(flow_context.flow_type, FlowType::Cond | FlowType::Match)
                            && flow_context.cond_branch_executed
                    } else {
                        false
                    };

                if should_skip_due_to_short_circuit {
                    // cond short-circuiting: a branch has already executed, skip this one
                    tracing::trace!(
                        "VM: Skipping branch '{}' due to cond short-circuiting (previous branch already executed)",
                        branch_name
                    );
                    // Track both branch_name and flow depth to prevent cross-flow interference
                    self.skip_until_branch_end = Some((branch_name, self.flow_contexts.len()));
                    self.instruction_pointer += 1;
                } else {
                    // Normal conditional execution: only execute branch if condition is true
                    let condition_val = self.get_register(condition)?;
                    let is_truthy = self.is_truthy(condition_val);
                    let branch_name_str = self.get_string_constant(branch_name)?;

                    tracing::trace!(
                        "VM: CondBranchStart '{}' - condition: {:?}, is_truthy: {}",
                        branch_name_str,
                        condition_val,
                        is_truthy
                    );

                    if is_truthy {
                        // Condition is true, execute the branch
                        tracing::trace!(
                            "VM: Executing branch '{}' (condition is true)",
                            branch_name_str
                        );
                        // Track which branch we're currently in
                        if let Some(flow_context) = self.flow_contexts.last_mut() {
                            flow_context.current_branch = Some(branch_name_str);
                        }
                        self.instruction_pointer += 1;
                    } else {
                        // Condition is false, skip to the end of this branch
                        tracing::trace!(
                            "VM: Skipping branch '{}' (condition is false)",
                            branch_name_str
                        );

                        // We need to skip this branch, but we can't easily jump to the end
                        // because we don't know which instruction list we're executing from.
                        // Instead, we'll set a flag to skip execution until we reach the matching CondBranchEnd
                        // Track both branch_name and flow depth to prevent cross-flow interference
                        self.skip_until_branch_end = Some((branch_name, self.flow_contexts.len()));
                        self.instruction_pointer += 1;
                    }
                }
            }

            Instruction::CondBranchEnd {
                branch_name,
                result,
            } => {
                let branch_name = *branch_name;
                let result = *result;
                // End of conditional branch - collect result (only reached if branch was executed)
                let result_val = self.get_register(result)?.clone();
                let branch_name_str = self.get_string_constant(branch_name)?;

                tracing::trace!(
                    "VM: CondBranchEnd '{}' - collecting result: {:?}",
                    branch_name_str,
                    result_val
                );

                // Store the branch result in the flow context
                // CRITICAL: Only store if this CondBranchEnd belongs to the current flow.
                // Check that current_branch matches (set by CondBranchStart when branch executes).
                // This prevents inner functions' CondBranchEnd from storing into outer FlowContexts.
                let should_store = if let Some(flow_context) = self.flow_contexts.last() {
                    if let Some(ref current) = flow_context.current_branch {
                        current == &branch_name_str
                    } else {
                        // current_branch is None - this flow's branch may have already ended
                        // or we're in a default branch scenario. Allow storage.
                        true
                    }
                } else {
                    false
                };

                if !should_store {
                    // This CondBranchEnd is from an inner function, not the current flow
                    // Skip it - the inner function's flow already stored its result
                    self.instruction_pointer += 1;
                } else if let Some(flow_context) = self.flow_contexts.last_mut() {
                    flow_context
                        .cond_branch_results
                        .push((branch_name_str, result_val));

                    // Clear current branch tracking
                    flow_context.current_branch = None;

                    // Mark that a branch has executed (for cond/match short-circuiting)
                    if matches!(flow_context.flow_type, FlowType::Cond | FlowType::Match) {
                        flow_context.cond_branch_executed = true;
                        // Skip all remaining branches including their condition evaluation code.
                        // The nesting counter (0) means the next EndFlow at this level is ours.
                        self.skip_remaining_cond_flow = Some(0);
                        tracing::trace!(
                            "VM: cond/match flow - marking branch as executed, skipping remaining branches"
                        );
                    }
                }

                self.instruction_pointer += 1;
            }

            Instruction::Pipe { dest, src } => {
                let dest = *dest;
                let src = *src;
                // Pipe operation for pipe flows
                let value = self.get_register(src)?.clone();

                // Track pipe step results for result modifiers
                if let Some(flow_context) = self.flow_contexts.last_mut()
                    && flow_context.flow_type == FlowType::Pipe
                {
                    let step_name = pipe_step_key(flow_context.pipe_step_results.len());
                    tracing::trace!("VM: Tracking pipe step '{}' = {:?}", step_name, value);
                    flow_context
                        .pipe_step_results
                        .push((step_name, value.clone()));
                }

                self.set_register(dest, value)?;
                self.instruction_pointer += 1;
            }

            Instruction::BeginFlow {
                flow_type,
                result_modifier,
                source,
                origin_name,
            } => {
                let flow_type = *flow_type;
                let result_modifier = *result_modifier;
                let origin_name = *origin_name;
                let tracing = self.call_tracing();
                // Begin a flow execution context
                tracing::trace!(
                    "VM: Beginning flow execution (type: {:?}, result_modifier: {:?})",
                    flow_type,
                    result_modifier
                );

                // Only recorded calls name the flow they were made in.
                let flow_id = if tracing == CallTracing::Recording {
                    Uuid::now_v7()
                } else {
                    Uuid::nil()
                };

                // A parallel flow collects its deferred bindings; the next
                // instruction is the LoadConst of its dependency levels.
                let parallel = (flow_type == FlowType::Parallel).then(|| {
                    Box::new(ParallelFlowContext {
                        deferred_thunks: Vec::new(),
                        dependency_levels: Vec::new(),
                        metadata_captured: false,
                    })
                });

                // For non-serial inline flows, emit a call:start event to track as a call record
                // Serial flows are the default and don't need tracking
                let (call_id, start_time) = match tracing {
                    CallTracing::Recording if flow_type != FlowType::Serial => {
                        let origin = origin_name.and_then(|id| self.get_string_constant(id).ok());
                        self.trace_inline_flow_start(
                            flow_type,
                            flow_id,
                            origin.as_deref(),
                            source.as_deref(),
                        )
                    }
                    CallTracing::Counting if flow_type != FlowType::Serial => {
                        self.count_call();
                        (None, None)
                    }
                    _ => (None, None),
                };

                let flow_context = FlowContext {
                    flow_id,
                    call_id,
                    start_time,
                    flow_type,
                    _result_modifier: result_modifier,
                    _flow_variables: Vec::new(),
                    flow_variable_refs: Vec::new(),

                    cond_branch_results: Vec::new(),
                    cond_branch_executed: false,
                    current_branch: None,
                    pipe_step_results: Vec::new(),
                    parallel,
                };

                self.flow_contexts.push(flow_context);
                self.instruction_pointer += 1;
            }

            Instruction::EndFlow { dest } => {
                let dest = *dest;
                // Ending a parallel flow runs its deferred bindings.
                if let Some(parallel_ctx) = self
                    .flow_contexts
                    .last_mut()
                    .and_then(|flow| flow.parallel.take())
                {
                    tracing::trace!(
                        "VM: EndFlow for parallel flow - executing {} deferred thunks in {} levels",
                        parallel_ctx.deferred_thunks.len(),
                        parallel_ctx.dependency_levels.len()
                    );

                    // Execute deferred thunks in TRUE parallel by dependency level
                    self.execute_parallel_flow(*parallel_ctx)?;
                }

                // End flow execution and collect results
                if let Some(flow_context) = self.flow_contexts.pop() {
                    // For Cond/Match flows (short-circuiting) with |one modifier and no matching
                    // conditional branches, the default branch (if any) has already stored its
                    // result in `dest`. In this case, we should NOT overwrite it with Null.
                    // This doesn't apply to CondAll/MatchAll (non-short-circuiting) or other modifiers.
                    let should_preserve_existing =
                        matches!(flow_context.flow_type, FlowType::Cond | FlowType::Match)
                            && matches!(
                                flow_context._result_modifier,
                                crate::lang::bytecode::FlowResultModifier::One
                            )
                            && flow_context.cond_branch_results.is_empty();

                    let result = if should_preserve_existing {
                        // Keep the existing value in dest (from default branch)
                        self.get_register(dest)?.clone()
                    } else {
                        self.collect_flow_result(&flow_context)?
                    };

                    // Emit call:stop event for inline flows (those with a call_id)
                    self.trace_inline_flow_stop(&flow_context, &result);

                    self.set_register(dest, result)?;
                } else {
                    return Err(VmError::runtime("No flow context to end".to_string()));
                }
                self.instruction_pointer += 1;
            }

            Instruction::DefineFunction { dest, function_id } => {
                let dest = *dest;
                let function_id = *function_id;
                // Create a user-defined function value
                let function_value = self.create_user_function_value(&function_id.to_string());
                self.set_register(dest, function_value)?;
                self.instruction_pointer += 1;
            }

            Instruction::Move { dest, src } => {
                let dest = *dest;
                let src = *src;
                let value = self.get_register(src)?.clone();
                self.set_register(dest, value)?;
                self.instruction_pointer += 1;
            }

            Instruction::Add { dest, left, right } => {
                let dest = *dest;
                let left = *left;
                let right = *right;
                let left_val = self.get_register(left)?;
                let right_val = self.get_register(right)?;
                let result = match (left_val, right_val) {
                    (Val::Int(a), Val::Int(b)) => crate::lang::hot::math::fast_add_int(*a, *b),
                    _ => self.add_values(left_val, right_val)?,
                };
                self.set_register(dest, result)?;
                self.instruction_pointer += 1;
            }

            Instruction::Eq { dest, left, right } => {
                let dest = *dest;
                let left = *left;
                let right = *right;
                let left_val = self.get_register(left)?;
                let right_val = self.get_register(right)?;
                let result = Val::Bool(left_val == right_val);
                self.set_register(dest, result)?;
                self.instruction_pointer += 1;
            }

            Instruction::StrEndsWith {
                dest,
                string,
                suffix,
            } => {
                let dest = *dest;
                let string = *string;
                let suffix = *suffix;
                let string_val = self.get_register(string)?;
                let suffix_val = self.get_register(suffix)?;
                let result = match (&string_val, &suffix_val) {
                    (Val::Str(s), Val::Str(suffix_s)) => Val::Bool(s.ends_with(&**suffix_s)),
                    _ => Val::Bool(false),
                };
                self.set_register(dest, result)?;
                self.instruction_pointer += 1;
            }

            Instruction::StrStartsWith {
                dest,
                string,
                prefix,
            } => {
                let dest = *dest;
                let string = *string;
                let prefix = *prefix;
                let string_val = self.get_register(string)?;
                let prefix_val = self.get_register(prefix)?;
                let result = match (&string_val, &prefix_val) {
                    (Val::Str(s), Val::Str(prefix_s)) => Val::Bool(s.starts_with(&**prefix_s)),
                    _ => Val::Bool(false),
                };
                self.set_register(dest, result)?;
                self.instruction_pointer += 1;
            }

            Instruction::Jump { offset } => {
                let offset = *offset;
                // Unconditional jump - offset is absolute instruction address
                self.instruction_pointer = offset as usize;
            }

            Instruction::JumpIf { condition, offset } => {
                let condition = *condition;
                let offset = *offset;
                let cond_val = self.get_register(condition)?;
                if cond_val.is_truthy() {
                    self.instruction_pointer = offset as usize;
                } else {
                    self.instruction_pointer += 1;
                }
            }

            Instruction::JumpIfNot { condition, offset } => {
                let condition = *condition;
                let offset = *offset;
                let cond_val = self.get_register(condition)?;
                if !cond_val.is_truthy() {
                    self.instruction_pointer = offset as usize;
                } else {
                    self.instruction_pointer += 1;
                }
            }

            Instruction::Call {
                dest,
                function,
                args_start,
                args_count,
            } => {
                let dest = *dest;
                let function = *function;
                let args_start = *args_start;
                let args_count = *args_count;
                tracing::trace!(
                    "VM: Call instruction - dest: {}, function: {}, args_start: {}, args_count: {}",
                    dest,
                    function,
                    args_start,
                    args_count
                );

                // Collect arguments from consecutive registers, prepared
                // for the callee's parameters
                let args = self.consume_registers(args_start, args_count as usize, moves)?;
                let args = self.prepare_args_for_register(function as RegisterId, args)?;

                // Get function information from the program
                tracing::trace!(
                    "VM: About to call execute_function_call with function register: {}",
                    function
                );
                let result = self.execute_function_call(function, args)?;
                tracing::trace!("VM: Call result: {:?}", result);
                self.set_register(dest, result)?;
                self.instruction_pointer += 1;
            }

            Instruction::CallWithSpread {
                dest,
                function,
                args_start,
                args_count,
                spread_mask,
            } => {
                let dest = *dest;
                let function = *function;
                let args_start = *args_start;
                let args_count = *args_count;
                let spread_mask = *spread_mask;
                tracing::trace!(
                    "VM: CallWithSpread instruction - dest: {}, function: {}, args_start: {}, args_count: {}, spread_mask: {:b}",
                    dest,
                    function,
                    args_start,
                    args_count,
                    spread_mask
                );

                // Collect arguments, spreading Vecs where indicated by spread_mask
                let dead = moves & flag::RANGE != 0;
                let mut args = Vec::with_capacity(args_count as usize);
                for i in 0..args_count {
                    let arg_reg = args_start + i as RegisterId;
                    let arg_val = self.consume_register(arg_reg, dead)?;
                    tracing::trace!("VM: CallWithSpread arg {}: {:?}", i, arg_val);

                    // Check if this argument should be spread
                    if (spread_mask >> i) & 1 == 1 {
                        // The spread operand is consumed: it must be a Vec.
                        let unwrapped_arg = self.unwrap_result_if_ok(&arg_val)?;
                        // A lazy parameter passes its args as a deferred Vec.
                        let unwrapped_arg = self.force_lazy(&unwrapped_arg)?;
                        let resolved_arg = self.resolve_call_arg(unwrapped_arg)?;
                        match &resolved_arg {
                            Val::Vec(elements) => {
                                tracing::trace!(
                                    "VM: Spreading {} elements from arg {}",
                                    elements.len(),
                                    i
                                );
                                for elem in elements.iter() {
                                    args.push(elem.clone());
                                }
                            }
                            _ => {
                                return Err(VmError::runtime(format!(
                                    "Cannot spread non-vector value: {:?}",
                                    resolved_arg
                                )));
                            }
                        }
                    } else {
                        args.push(arg_val);
                    }
                }
                // Every argument, spread or not, is prepared for the callee.
                let args = self.prepare_args_for_register(function as RegisterId, args)?;

                tracing::trace!("VM: CallWithSpread final args count: {}", args.len());

                // Execute the function call - `function` is a register like in `Call`
                let result = self.execute_function_call(function, args)?;
                tracing::trace!("VM: CallWithSpread result: {:?}", result);
                self.set_register(dest, result)?;
                self.instruction_pointer += 1;
            }

            Instruction::CallNative {
                dest,
                function,
                args_start,
                args_count,
            } => {
                let dest = *dest;
                let function = *function;
                let args_start = *args_start;
                let args_count = *args_count;
                // Get function information to determine if this is a variable lookup
                let function_info =
                    self.program
                        .functions
                        .get(function as usize)
                        .ok_or_else(|| {
                            VmError::runtime(format!("Invalid function ID: {}", function))
                        })?;

                let namespace = function_info.namespace.clone();
                let name = function_info.name.clone();

                // This is a direct native function call
                let function_name = format!("{}/{}", namespace, name);

                // Collect arguments from consecutive registers, prepared for
                // the native
                let args = self.consume_registers(args_start, args_count as usize, moves)?;
                let args = self.prepare_call_args(CallTarget::Native(&function_name), args)?;
                let result = match self.call_hotlib_function(&function_name, &args) {
                    Ok(v) => v,
                    Err(e) => {
                        if self.error_capture_active {
                            let mut m = ValIndexMap::default();
                            m.insert(Val::from("error"), Val::from(e.to_string()));
                            Val::map(m)
                        } else {
                            return Err(e);
                        }
                    }
                };
                self.set_register(dest, result)?;
                self.instruction_pointer += 1;
            }

            Instruction::CallLambda {
                dest,
                lambda,
                args_start,
                args_count,
            } => {
                let dest = *dest;
                let lambda = *lambda;
                let args_start = *args_start;
                let args_count = *args_count;
                // Get the lambda from the register
                let lambda_val = self.get_register(lambda)?.clone();

                // Collect arguments from consecutive registers, prepared for
                // the lambda's parameters
                let args = self.consume_registers(args_start, args_count as usize, moves)?;
                let args = self.prepare_call_args(CallTarget::Value(&lambda_val), args)?;

                // Execute the lambda
                let result = match self.execute_lambda_args(&lambda_val, args.into()) {
                    Ok(v) => v,
                    Err(e) => {
                        if self.error_capture_active {
                            let mut m = ValIndexMap::default();
                            m.insert(Val::from("error"), Val::from(e.to_string()));
                            Val::map(m)
                        } else {
                            return Err(e);
                        }
                    }
                };
                self.set_register(dest, result)?;
                self.instruction_pointer += 1;
            }

            Instruction::CallUserFunction {
                dest,
                function_id,
                args_start,
                args_count,
            } => {
                let dest = *dest;
                let mut function_id = *function_id;
                let args_start = *args_start;
                let args_count = *args_count;
                tracing::trace!(
                    "VM: Executing CallUserFunction instruction (function_id: {}, args_count: {})",
                    function_id,
                    args_count
                );

                // Collect arguments from consecutive registers
                let args = self.consume_registers(args_start, args_count as usize, moves)?;

                // Overload dispatch and implicit coercion at the
                // static-dispatch boundary. The compiler may have picked
                // `function_id` from the arity-only key (because compile-time
                // arg types weren't known), so a same-arity sibling that fits
                // the actual arg types better is called instead (see
                // `overload_for_args`), with the arguments prepared for its
                // parameters: one that declares a `Result` receives an Err.
                // `coerce_call_args` then applies any implicit arrows to the
                // parameters of the function called.
                if let Some(chosen) = self.overload_for_args(function_id, &args)? {
                    function_id = chosen;
                }
                let args = self.prepare_call_args(CallTarget::Function(function_id), args)?;
                let args = self.coerce_call_args(function_id, args)?;

                // Execute the user function directly
                let result = match self.execute_user_function(function_id, args.into()) {
                    Ok(v) => v,
                    Err(e) => {
                        if self.error_capture_active {
                            let mut m = ValIndexMap::default();
                            m.insert(Val::from("error"), Val::from(e.to_string()));
                            Val::map(m)
                        } else {
                            return Err(e);
                        }
                    }
                };
                tracing::trace!("VM: CallUserFunction result: {:?}", result);
                self.set_register(dest, result)?;
                self.instruction_pointer += 1;
            }

            Instruction::TemplateInterpolate {
                dest,
                parts_start,
                parts_count,
            } => {
                let dest = *dest;
                let parts = self.consume_registers(*parts_start, *parts_count as usize, moves)?;
                let value = self.interpolate_template(parts)?;
                self.set_register(dest, value)?;
                self.instruction_pointer += 1;
            }

            Instruction::LoadVar { dest, var_name } => {
                let dest = *dest;
                let var_name = *var_name;
                let name = self.get_constant_string(var_name)?;
                tracing::trace!(
                    "VM: LoadVar trying to load variable '{}' (constant ID {})",
                    name,
                    var_name
                );
                let value = if moves & (flag::VAR | flag::REBOUND | flag::FIELD) != 0 {
                    self.take_variable(&name, moves)?
                } else {
                    self.load_variable(&name)?
                };

                self.set_register(dest, value)?;
                self.instruction_pointer += 1;
            }

            Instruction::LoadVarOrDefault {
                dest,
                var_name,
                default_value,
            } => {
                let dest = *dest;
                let var_name = *var_name;
                let default_value = *default_value;
                let name = self.get_constant_string(var_name)?;
                tracing::trace!(
                    "VM: LoadVarOrDefault trying to load variable '{}' (constant ID {})",
                    name,
                    var_name
                );

                // Try to load the variable, but use default if it doesn't exist
                let found = if moves & (flag::REBOUND | flag::FIELD) != 0 {
                    self.take_variable(&name, moves)
                } else {
                    self.lookup_variable(&name)
                };
                let value = match found {
                    Ok(val) => val,
                    Err(_) => {
                        // Variable doesn't exist, use default value
                        self.load_constant(default_value)?
                    }
                };

                self.set_register(dest, value)?;
                self.instruction_pointer += 1;
            }

            Instruction::StoreVar { var_name, value } => {
                let var_name = *var_name;
                let value = *value;
                let name = self.get_constant_string(var_name)?;
                let val = self.get_register(value)?.clone();

                tracing::trace!("VM StoreVar - storing '{}' = {:?}", name, val);

                // Track variable assignments in flow contexts for result modifiers
                if let Some(flow_context) = self.own_flow_context_mut() {
                    // Only track for serial/parallel flows (all have result modifiers when using BeginFlow/EndFlow)
                    if matches!(
                        flow_context.flow_type,
                        FlowType::Serial | FlowType::Parallel
                    ) {
                        tracing::trace!(
                            "VM: Tracking variable assignment '{}' = {:?} in flow",
                            name,
                            val
                        );
                        flow_context
                            .flow_variable_refs
                            .push((name.to_string(), val.clone()));
                    }
                }

                self.store_variable(&name, val.clone())?;

                self.instruction_pointer += 1;
            }

            // Deferred variable expression for parallel flow execution
            Instruction::DeferredVarExpr { var_name, thunk } => {
                let var_name = *var_name;
                let thunk = *thunk;
                let name = self.get_constant_string(var_name)?;
                let thunk_val = self.get_register(thunk)?.clone();

                tracing::trace!(
                    "VM: DeferredVarExpr - buffering thunk for '{}' for parallel execution",
                    name
                );

                // Buffer the thunk for parallel execution at EndFlow
                if let Some(parallel_ctx) = self
                    .flow_contexts
                    .last_mut()
                    .and_then(|flow| flow.parallel.as_deref_mut())
                {
                    parallel_ctx.deferred_thunks.push(DeferredVarThunk {
                        var_name: name.to_string(),
                        thunk: thunk_val,
                    });
                } else {
                    // If not in parallel context, evaluate immediately (fallback)
                    tracing::warn!(
                        "VM: DeferredVarExpr outside parallel flow, evaluating immediately"
                    );
                    let result = self.execute_thunk(&thunk_val)?;
                    self.store_variable(&name, result.clone())?;

                    // Track in flow context if present
                    if let Some(flow_context) = self.own_flow_context_mut() {
                        flow_context
                            .flow_variable_refs
                            .push((name.to_string(), result));
                    }
                }

                self.instruction_pointer += 1;
            }

            Instruction::SetNamespace { namespace } => {
                let namespace = *namespace;
                let namespace_name = self.get_constant_string(namespace)?;
                tracing::trace!(
                    "VM: Setting current namespace from '{}' to '{}'",
                    self.current_namespace,
                    namespace_name
                );
                self.current_namespace = namespace_name.to_string();

                // Ensure the new namespace has a ns variable pointing to itself
                self.ensure_namespace_has_ns_variable(&namespace_name)?;

                self.instruction_pointer += 1;
            }

            Instruction::StoreGlobal {
                namespace,
                var_name,
                value,
            } => {
                let namespace = *namespace;
                let var_name = *var_name;
                let value = *value;
                let namespace_name = self.get_constant_string(namespace)?;
                let name = self.get_constant_string(var_name)?;
                let val = self.get_register(value)?.clone();

                tracing::trace!(
                    "VM StoreGlobal - storing '{}' in namespace '{}'",
                    name,
                    namespace_name
                );

                // Store directly in the specified namespace
                self.insert_namespace_var(&namespace_name, name.to_string(), val);

                self.instruction_pointer += 1;
            }

            Instruction::LoadGlobal {
                dest,
                namespace,
                var_name,
            } => {
                let dest = *dest;
                let namespace = *namespace;
                let var_name = *var_name;
                let namespace_name = self.get_constant_string(namespace)?;
                let name = self.get_constant_string(var_name)?;

                let value = self
                    .namespace_variables
                    .get(namespace_name.as_ref() as &str)
                    .and_then(|vars| vars.get(name.as_ref() as &str))
                    .cloned()
                    .unwrap_or(Val::Null);

                tracing::trace!(
                    "VM LoadGlobal - loaded '{}' from namespace '{}': {:?}",
                    name,
                    namespace_name,
                    value
                );

                self.set_register(dest, value)?;
                self.instruction_pointer += 1;
            }

            Instruction::LoadScoped {
                dest,
                var_name,
                scope_depth,
            } => {
                let dest = *dest;
                let var_name = *var_name;
                let scope_depth = *scope_depth;
                let name = self.get_constant_string(var_name)?;
                let value = self
                    .lookup_variable_at_depth(&name, scope_depth as usize)
                    .ok_or_else(|| {
                        VmError::runtime(format!(
                            "Variable '{}' not found at depth {}",
                            name, scope_depth
                        ))
                    })?;
                self.set_register(dest, value)?;
                self.instruction_pointer += 1;
            }

            Instruction::StoreScoped {
                var_name,
                value,
                scope_depth,
            } => {
                let var_name = *var_name;
                let value = *value;
                let scope_depth = *scope_depth;
                let name = self.get_constant_string(var_name)?;
                let val = self.get_register(value)?.clone();
                self.store_variable_at_depth(&name, val, scope_depth as usize)?;
                self.instruction_pointer += 1;
            }

            Instruction::EnterScope { scope_type } => {
                let scope_type = *scope_type;
                let parent_depth = Some(self.scope_stack.len() - 1);
                self.scope_stack
                    .push(LexicalScope::new(scope_type, parent_depth));
                self.instruction_pointer += 1;
            }

            Instruction::ExitScope => {
                if self.scope_stack.len() > 1 {
                    // Keep at least the global scope
                    self.scope_stack.pop();
                }
                self.instruction_pointer += 1;
            }

            Instruction::CaptureVar {
                dest,
                var_name,
                scope_depth,
            } => {
                let dest = *dest;
                let var_name = *var_name;
                let scope_depth = *scope_depth;
                let name = self.get_constant_string(var_name)?;
                let value = self
                    .lookup_variable_at_depth(&name, scope_depth as usize)
                    .ok_or_else(|| {
                        VmError::runtime(format!(
                            "Variable '{}' not found at depth {}",
                            name, scope_depth
                        ))
                    })?;
                self.set_register(dest, value)?;
                self.instruction_pointer += 1;
            }

            Instruction::DotAccess {
                dest,
                object,
                property,
            } => {
                let dest = *dest;
                let object = *object;
                let property = *property;
                // Execute dot access (property access)
                let key = self.get_constant(property)?;
                let taken = if moves & flag::PART != 0 {
                    self.take_part(object, &key)
                } else if moves & flag::FIELD != 0 {
                    self.take_field(object, &key)
                } else {
                    None
                };
                if let Some(part) = taken {
                    self.set_register(dest, part)?;
                    self.instruction_pointer += 1;
                    return Ok(());
                }
                let object_val = self.get_register(object)?.clone();

                let object_val = self.unwrap_result_if_ok(&object_val)?;
                let result = self.access_constant_property(&object_val, &key)?;
                self.set_register(dest, result)?;
                self.instruction_pointer += 1;
            }

            Instruction::DotAccessOrDefault {
                dest,
                object,
                property,
                default_value,
            } => {
                let dest = *dest;
                let object = *object;
                let property = *property;
                // Execute property access while constructing a deep path.
                let key = self.get_constant(property)?;
                if moves & flag::PART != 0
                    && let Some(part) = self.take_part(object, &key)
                {
                    self.set_register(dest, part)?;
                    self.instruction_pointer += 1;
                    return Ok(());
                }
                let object_val = self.get_register(object)?.clone();

                let object_val = self.unwrap_result_if_ok(&object_val)?;
                // Missing ordinary fields are represented by Null. Semantic
                // errors (including a nested Result.Err) must still unwind;
                // treating them as a missing field would silently consume the
                // error during deep-path construction.
                let result = self.access_constant_property(&object_val, &key)?;
                let result = if matches!(&result, Val::Null) {
                    self.load_constant(*default_value)?
                } else {
                    result
                };

                self.set_register(dest, result)?;
                self.instruction_pointer += 1;
            }

            Instruction::DynamicDotAccess {
                dest,
                object,
                property,
            } => {
                let dest = *dest;
                let object = *object;
                let property = *property;
                // Execute dynamic dot access (property access with runtime key/index)
                let property_val = self.get_register(property)?.clone();
                if moves & flag::PART != 0
                    && let Some(part) = self.take_part(object, &property_val)
                {
                    self.set_register(dest, part)?;
                    self.instruction_pointer += 1;
                    return Ok(());
                }
                let object_val = self.get_register(object)?.clone();

                let result = self.access_dynamic_property(&object_val, &property_val)?;

                self.set_register(dest, result)?;
                self.instruction_pointer += 1;
            }

            Instruction::DotSet {
                object,
                property,
                value,
                back,
            } => {
                let object = *object;
                let property = *property;
                let value = *value;
                let back = *back;
                // Execute dot assignment (property setting)
                let key = self.get_constant(property)?;
                let new_value = self.get_register(value)?.clone();
                if back && is_failed_update(&new_value) {
                    self.set_register(object, new_value)?;
                    self.instruction_pointer += 1;
                    return Ok(());
                }
                // The register gives its value up for the write, which is
                // then in place unless something else holds the object.
                let mut object_val = self.take_register(object)?;

                // Set the property on the object, and store it back to the
                // register whether or not the write succeeded
                let written = self.set_constant_property(&mut object_val, &key, new_value);
                self.set_register(object, object_val)?;
                written?;
                self.instruction_pointer += 1;
            }

            Instruction::DynamicDotSet {
                object,
                property,
                value,
                back,
            } => {
                let object = *object;
                let property = *property;
                let value = *value;
                let back = *back;
                // Execute dynamic dot assignment (property setting with runtime key/index)
                let property_val = self.get_register(property)?.clone();
                let new_value = self.get_register(value)?.clone();
                if back && is_failed_update(&new_value) {
                    self.set_register(object, new_value)?;
                    self.instruction_pointer += 1;
                    return Ok(());
                }
                let mut object_val = self.take_register(object)?;

                let written = self.set_dynamic_property(&mut object_val, &property_val, new_value);
                self.set_register(object, object_val)?;
                written?;
                self.instruction_pointer += 1;
            }

            Instruction::VecAppend { vec, value } => {
                let vec = *vec;
                let value = *value;
                // Append value to vector (items[] = value syntax)
                let new_value = self.get_register(value)?.clone();
                // As `DotSet`, the register gives its value up for the write.
                let vec_val = self.take_register(vec)?;
                let vec_val = append_to_vec(vec_val, new_value)?;
                self.set_register(vec, vec_val)?;
                self.instruction_pointer += 1;
            }

            Instruction::GetTypePath { dest, value } => {
                let dest = *dest;
                let value = *value;
                // Get the type path for any value (including primitives)
                let val = self.get_register(value)?.clone();
                let type_path = self.get_value_type_path(&val);
                self.set_register(dest, Val::from(type_path))?;
                self.instruction_pointer += 1;
            }

            Instruction::IsType {
                dest,
                value,
                type_path,
            } => {
                let dest = *dest;
                let value = *value;
                let type_path = *type_path;
                // Unified type checking for match and is-type function
                // Handles primitives, custom types, and enum variants
                // No auto-unwrapping - Result.Err values are checked directly
                let val = self.get_register(value)?.clone();
                let expected_type_path = match self.get_register(type_path)? {
                    Val::Str(s) => (**s).to_owned(),
                    other => {
                        return Err(VmError::runtime(format!(
                            "IsType expected string type path, got {:?}",
                            other
                        )));
                    }
                };

                // The same type, a variant of the enum named ("Result.Ok"
                // for "Result"), a member of a union named, or a record for
                // `Map` (see `value_is_of_type`).
                let is_match = self.value_is_of_type(&val, &expected_type_path)?;

                self.set_register(dest, Val::Bool(is_match))?;
                self.instruction_pointer += 1;
            }

            Instruction::ConsumeResult { dest, value } => {
                let subject = self.get_register(*value)?.clone();
                let subject = self.consume_match_subject(subject)?;
                self.set_register(*dest, subject)?;
                self.instruction_pointer += 1;
            }

            Instruction::EnsureResult { dest, value } => {
                let dest = *dest;
                let value = *value;
                let val = self.get_register(value)?.clone();

                // A lazy value (a `fn match` over Result arms takes its first
                // parameter lazily) is forced here: an Err value comes back
                // intact, and a halt while computing it propagates.
                let val = self.force_lazy(&val)?;

                let type_path = self.get_value_type_path(&val);
                // If already a Result type, leave unchanged
                let result = if type_path == "::hot::type/Result.Ok"
                    || type_path == "::hot::type/Result.Err"
                {
                    val
                } else {
                    // Wrap in Result.Ok
                    let mut map = ValIndexMap::default();
                    map.insert(Val::from("$type"), Val::from("::hot::type/Result.Ok"));
                    map.insert(Val::from("$val"), val);
                    Val::map(map)
                };
                self.set_register(dest, result)?;
                self.instruction_pointer += 1;
            }

            Instruction::CallLibBuiltin {
                dest,
                function,
                args,
            } => {
                let dest = *dest;
                let function = *function;
                let args = *args;
                // Call Rust hotlib function explicitly
                let function_val = self.get_register(function)?.clone();

                // LAZY ARGUMENT HANDLING: Check if args contain lazy thunks before evaluating
                let args_val = self.consume_register(args, moves & flag::SECOND != 0)?;

                let function_name = self.value_to_string(&function_val);
                // CallLibBuiltin instruction executing
                tracing::trace!("VM: CallLibBuiltin handling function: {}", function_name);

                tracing::trace!(
                    "VM: CallLibBuiltin - function: '{}', args_val: {:?}",
                    function_name,
                    args_val
                );

                // For call-lib, handle both normal arguments and lazy lambdas intelligently
                // Check if this is a call-lib invocation (function reference or args are lambdas)
                let is_call_lib = function_name == "<Lambda>"
                    || matches!(&function_val, Val::Box(b) if b.as_any().downcast_ref::<crate::lang::bytecode::LambdaInfo>().is_some())
                    || matches!(&args_val, Val::Box(b) if b.as_any().downcast_ref::<crate::lang::bytecode::LambdaInfo>().is_some());

                if is_call_lib {
                    // Detected call-lib invocation
                    let result = match self.execute_call_lib_builtin(&[function_val, args_val]) {
                        Ok(v) => v,
                        Err(e) => {
                            if self.error_capture_active {
                                let mut m = ValIndexMap::default();
                                m.insert(Val::from("error"), Val::from(e.to_string()));
                                Val::map(m)
                            } else {
                                return Err(e);
                            }
                        }
                    };
                    self.set_register(dest, result)?;
                    self.instruction_pointer += 1;
                    return Ok(());
                }

                // Regular hotlib function call (not call-lib). The argument
                // Vec gives its items up when nothing else holds it.
                let args_owned = match args_val {
                    Val::Vec(vec) => Arc::unwrap_or_clone(vec).into_inner(),
                    // Single argument, wrap in slice
                    other => vec![other],
                };
                // Strict-argument law: same preparation as ordinary calls
                // (Ok auto-unwraps, Err halts, thunks pass through).
                let args_prepared = self.prepare_lib_call_args(&function_name, args_owned)?;

                let result = match self.execute_call_lib_owned(&function_name, args_prepared) {
                    Ok(v) => v,
                    Err(e) => {
                        if self.error_capture_active {
                            let mut m = ValIndexMap::default();
                            m.insert(Val::from("error"), Val::from(e.to_string()));
                            Val::map(m)
                        } else {
                            return Err(e);
                        }
                    }
                };
                self.set_register(dest, result)?;
                self.instruction_pointer += 1;
            }

            Instruction::Return { value } => {
                let value = *value;
                // Return instruction - set the return value and exit function
                let return_val = self.get_register(value)?;
                tracing::trace!("VM: Return instruction - returning value: {:?}", return_val);

                // For now, we'll store the return value in a special register
                // In a full implementation, this would handle function call stack properly
                self.set_register(0, return_val.clone())?; // Use register 0 as return register

                // Set a flag to indicate function should exit
                // For now, we'll just continue execution - this is a simplified implementation
                self.instruction_pointer += 1;
            }

            Instruction::MakeVec {
                dest,
                elements_start,
                count,
            } => {
                let dest = *dest;
                let elements_start = *elements_start;
                let count = *count;
                // Create vector from consecutive registers
                let elements = self.consume_registers(elements_start, count as usize, moves)?;

                let vector_val = Val::vec(elements);
                self.set_register(dest, vector_val)?;
                self.instruction_pointer += 1;
            }

            Instruction::MakeMap {
                dest,
                entries_start,
                count,
            } => {
                let dest = *dest;
                let count = *count as usize;
                let entries = self.consume_registers(*entries_start, 2 * count, moves)?;
                let mut map =
                    crate::val::ValIndexMap::with_capacity_and_hasher(count, Default::default());
                let mut entries = entries.into_iter();
                while let (Some(key), Some(value)) = (entries.next(), entries.next()) {
                    key.check_shape("map key").map_err(VmError::runtime)?;
                    map.insert(key, value);
                }
                self.set_register(dest, Val::map(map))?;
                self.instruction_pointer += 1;
            }

            Instruction::VecPush { vec, value } => {
                let vec = *vec;
                let value = *value;
                // Push a value onto a vector (modifies vec in place)
                let value_to_push = self.get_register(value)?.clone();
                let vec_val = self.take_register(vec)?;

                if let Val::Vec(mut elements) = vec_val {
                    crate::val::make_mut(&mut elements).push(value_to_push);
                    self.set_register(vec, Val::Vec(elements))?;
                } else {
                    return Err(VmError::runtime(format!(
                        "VecPush: expected Vec, got {:?}",
                        vec_val
                    )));
                }
                self.instruction_pointer += 1;
            }

            Instruction::MakeVecWithSpread {
                dest,
                elements_start,
                count,
                spread_mask,
            } => {
                let dest = *dest;
                let elements_start = *elements_start;
                let count = *count;
                let spread_mask = *spread_mask;
                // Create vector from consecutive registers, spreading elements marked in spread_mask
                let dead = moves & flag::RANGE != 0;
                let mut elements = crate::val::ValVec::from(Vec::new());
                for i in 0..count {
                    let element_reg = elements_start + i as RegisterId;
                    let element_val = self.consume_register(element_reg, dead)?;

                    // Check if this element should be spread
                    if (spread_mask >> i) & 1 == 1 {
                        // Spread this element - it should be a Vec
                        match element_val {
                            Val::Vec(inner_elements) => {
                                if elements.is_empty() {
                                    crate::val::note_write(&inner_elements);
                                }
                                let inner = Arc::unwrap_or_clone(inner_elements);
                                if elements.is_empty() {
                                    // A leading spread (`[...items, x]`)
                                    // keeps its own storage when nothing
                                    // else holds it.
                                    elements = inner;
                                } else {
                                    check_spread_size(elements.len(), inner.len())?;
                                    elements.extend(inner);
                                }
                            }
                            Val::Null => {
                                // Null spreads to nothing
                            }
                            _ => {
                                // Non-Vec values are added as-is (graceful fallback)
                                tracing::warn!(
                                    "VM: MakeVecWithSpread expected Vec for spread element {}, got {:?}",
                                    i,
                                    element_val
                                );
                                elements.push(element_val);
                            }
                        }
                    } else {
                        // Regular element - add as-is
                        elements.push(element_val);
                    }
                }

                let vector_val = Val::Vec(Arc::new(elements));
                self.set_register(dest, vector_val)?;
                self.instruction_pointer += 1;
            }

            Instruction::ExtractInnerVal { dest, src } => {
                let dest = *dest;
                let src = *src;
                // Extract $val from a typed object for variant construction.
                // If the input has both $type and $val fields, extract the $val.
                // Otherwise, return the input as-is.
                // This allows both `Variant({...})` and `Variant(Type({...}))` to work equivalently.
                let src_val = self.get_register(src)?.clone();
                let extracted = match &src_val {
                    Val::Map(map) if crate::val::tagged_type_name(map).is_some() => {
                        map.get(&Val::from("$val")).cloned().unwrap_or(src_val)
                    }
                    _ => src_val,
                };
                self.set_register(dest, extracted)?;
                self.instruction_pointer += 1;
            }

            Instruction::CheckConstraint {
                dest,
                src,
                spec,
                test,
            } => {
                let (dest, src, spec, test) = (*dest, *src, *spec, *test);
                let value = self.get_register(src)?.clone();
                let spec = self.get_constant(spec)?;
                let result = self.execute_check_constraint(value, &spec, test)?;
                self.set_register(dest, result)?;
                self.instruction_pointer += 1;
            }
            Instruction::CheckParam {
                var_name,
                spec,
                mask,
                each,
            } => {
                if let Some(error) = self.execute_check_param(*var_name, *spec, *mask, *each)? {
                    self.set_register(0, error)?;
                    self.instruction_pointer = usize::MAX;
                    return Ok(());
                }
                self.instruction_pointer += 1;
            }
            Instruction::ProvenArgs { function_id, mask } => {
                self.pending_proven = Some((*function_id, *mask));
                self.instruction_pointer += 1;
            }

            Instruction::ConstructTyped {
                dest,
                src,
                type_info,
            } => {
                let dest = *dest;
                let src = *src;
                let type_info = *type_info;
                // Construct a typed object with recursive nested type construction.
                // type_info is a map: {$type: "TypeName", $fields: {field_name: "TypeName", ...}}
                let src_val = self.get_register(src)?.clone();
                let type_info_val = self.get_constant(type_info)?.clone();

                let result = self.construct_typed_recursive(&src_val, &type_info_val)?;
                self.set_register(dest, result)?;
                self.instruction_pointer += 1;
            }

            Instruction::SetElement {
                collection,
                index,
                value,
            } => {
                let collection = *collection;
                let index = *index;
                let value = *value;
                let index_val = self.get_register(index)?.clone();
                index_val.check_shape("map key").map_err(VmError::runtime)?;
                let value_val = self.get_register(value)?.clone();
                let collection_val = self.take_register(collection)?;

                match collection_val {
                    Val::Map(mut map) => {
                        // Set element in map
                        crate::val::make_mut(&mut map).insert(index_val, value_val);
                        self.set_register(collection, Val::Map(map))?;
                    }
                    Val::Vec(mut vec) => {
                        // Set element in vector (if index is an integer)
                        if let Val::Int(idx) = index_val {
                            if idx >= 0 && (idx as usize) < vec.len() {
                                crate::val::make_mut(&mut vec)[idx as usize] = value_val;
                                self.set_register(collection, Val::Vec(vec))?;
                            } else {
                                return Err(VmError::runtime(format!(
                                    "Vector index {} out of bounds (length: {})",
                                    idx,
                                    vec.len()
                                )));
                            }
                        } else {
                            return Err(VmError::runtime(format!(
                                "Vector index must be an integer, got: {:?}",
                                index_val
                            )));
                        }
                    }
                    _ => {
                        return Err(VmError::runtime(format!(
                            "SetElement can only be used on maps or vectors, got: {:?}",
                            collection_val
                        )));
                    }
                }

                self.instruction_pointer += 1;
            }

            Instruction::MergeMaps { dest, source } => {
                let dest = *dest;
                let source = *source;
                let source_val = self.get_register(source)?.clone();
                let dest_val = self.take_register(dest)?;
                // A spread contributes a constructed value's fields, not its
                // internal `$type`/`$val` wrapper keys.
                let merged = merge_map_spread_owned(dest_val, source_val)?;
                self.set_register(dest, merged)?;

                self.instruction_pointer += 1;
            }

            Instruction::BeginErrorCapture => {
                self.error_capture_active = true;
                self.instruction_pointer += 1;
            }

            Instruction::EndErrorCapture => {
                self.error_capture_active = false;
                self.instruction_pointer += 1;
            }

            Instruction::ReturnIfErr { src } => {
                let src = *src;
                let val = self.get_register(src)?.clone();
                if val.is_err() {
                    // Value is an error - return it immediately
                    self.set_register(0, val)?; // Put in return register
                    self.instruction_pointer = usize::MAX; // Signal early return
                    return Ok(()); // Exit instruction execution
                }
                // Not an error - continue to next instruction
                self.instruction_pointer += 1;
            }

            Instruction::WrapOk { dest, src } => {
                let dest = *dest;
                let src = *src;
                let val = self.get_register(src)?.clone();
                let mut m = ValIndexMap::default();
                m.insert(Val::from("ok"), val);
                self.set_register(dest, Val::map(m))?;
                self.instruction_pointer += 1;
            }

            Instruction::RegisterLocalImplementation {
                source_type,
                target_type,
                implementation_function_name,
            } => {
                let source_type = *source_type;
                let target_type = *target_type;
                let implementation_function_name = *implementation_function_name;
                // Register a type implementation in the current lexical scope
                let source_type_str = self.get_string_constant(source_type)?;
                let target_type_str = self.get_string_constant(target_type)?;
                let impl_fn_str = self.get_string_constant(implementation_function_name)?;
                if let Some(current_scope) = self.scope_stack.last_mut() {
                    current_scope.add_local_implementation(
                        (*source_type_str).to_owned(),
                        (*target_type_str).to_owned(),
                        (*impl_fn_str).to_owned(),
                    );
                } else {
                    tracing::warn!("VM: No current scope for RegisterLocalImplementation");
                }
                self.instruction_pointer += 1;
            }

            // Older bytecode registered a type declared in a body with its
            // scope; such a type now has a name of its own.
            Instruction::RegisterLocalType { .. } => {
                self.instruction_pointer += 1;
            }

            _ => {
                return Err(VmError::runtime(format!(
                    "Unimplemented: {:?}",
                    instruction
                )));
            }
        }

        Ok(())
    }

    fn load_constant(&mut self, constant_id: ConstantId) -> VmResult<Val> {
        let constant = self
            .program
            .constants
            .get(constant_id as usize)
            .ok_or(VmError::InvalidConstant(constant_id))?;

        let val = match constant {
            Constant::Val(v) => {
                // Clone to avoid aliasing immutable borrow while mutably resolving
                let v_clone = v.clone();

                let resolved = self.resolve_variable_references_in_val(&v_clone)?;

                tracing::trace!(
                    "VM: LoadConstant ID {} resolved Val({:?}) to {:?}",
                    constant_id,
                    v_clone,
                    resolved
                );
                resolved
            }
            Constant::FunctionRef(name) => {
                // A function value, the same one `LoadFunctionRef` loads.
                let boxed = crate::lang::runtime::function_ref::function_ref(name.to_string());
                tracing::trace!(
                    "VM: LoadConstant ID {} resolved FunctionRef({}) to {:?}",
                    constant_id,
                    name,
                    boxed
                );
                boxed
            }
            Constant::TypeRef(type_name) => {
                // Type references are represented as strings — cheap Arc clone
                let str_val = Val::from(Arc::clone(type_name));
                tracing::trace!(
                    "VM: LoadConstant ID {} resolved TypeRef({}) to {:?}",
                    constant_id,
                    type_name,
                    str_val
                );
                str_val
            }
            Constant::StringRef(s) => {
                // String references are represented as strings — cheap Arc clone
                let str_val = Val::from(Arc::clone(s));
                tracing::trace!(
                    "VM: LoadConstant ID {} resolved StringRef({}) to {:?}",
                    constant_id,
                    s,
                    str_val
                );
                str_val
            }
            Constant::VariantTypeRef(type_ref) => {
                // Variant type references are boxed TypeRef objects
                let boxed = Val::Box(Box::new(type_ref.clone()));
                tracing::trace!(
                    "VM: LoadConstant ID {} resolved VariantTypeRef({}) to {:?}",
                    constant_id,
                    type_ref.name,
                    boxed
                );
                boxed
            }
        };

        Ok(val)
    }

    /// Get a string from the constant pool by ConstantId
    fn get_string_constant(&self, constant_id: ConstantId) -> VmResult<Arc<str>> {
        let constant = self
            .program
            .constants
            .get(constant_id as usize)
            .ok_or(VmError::InvalidConstant(constant_id))?;

        match constant {
            Constant::StringRef(s) => Ok(Arc::clone(s)),
            Constant::FunctionRef(s) => Ok(Arc::clone(s)),
            Constant::TypeRef(s) => Ok(Arc::clone(s)),
            Constant::VariantTypeRef(type_ref) => Ok(type_ref.name.as_str().into()),
            Constant::Val(Val::Str(s)) => Ok(s.to_arc()),
            _ => Err(VmError::runtime(format!(
                "Expected string constant at index {}, got {:?}",
                constant_id, constant
            ))),
        }
    }

    /// Returns true when a value nested inside a collection would be rewritten
    /// by `resolve_variable_references_in_val`: boxed `FnCall`/`AstNode` values
    /// are executed in place, everything else is copied verbatim. Lambdas
    /// (`LambdaInfo`) are preserved as-is, so they don't count.
    fn val_element_needs_resolution(val: &Val) -> bool {
        match val {
            Val::Box(b) => {
                let any = b.as_any();
                any.downcast_ref::<crate::lang::ast::FnCall>().is_some()
                    || any.downcast_ref::<crate::lang::ast::AstNode>().is_some()
            }
            Val::Map(map) => map.values().any(Self::val_element_needs_resolution),
            Val::Vec(vec) => vec.iter().any(Self::val_element_needs_resolution),
            _ => false,
        }
    }

    /// Returns true when `resolve_variable_references_in_val` would produce
    /// anything other than a verbatim copy of `val`. Only Map/Vec containers
    /// holding boxed AST nodes are rewritten; top-level boxes are cloned as-is.
    fn val_needs_resolution(val: &Val) -> bool {
        match val {
            Val::Map(map) => map.values().any(Self::val_element_needs_resolution),
            Val::Vec(vec) => vec.iter().any(Self::val_element_needs_resolution),
            _ => false,
        }
    }

    /// Resolve variable references in a Val (for legacy compatibility)
    fn resolve_variable_references_in_val(&mut self, val: &Val) -> VmResult<Val> {
        // Fast path: nothing inside needs evaluation, so the rebuild below
        // would be an element-by-element copy. A plain clone is semantically
        // identical and avoids re-allocating every nested Map/Vec on every
        // call-argument and constant load.
        if !Self::val_needs_resolution(val) {
            return Ok(val.clone());
        }
        match val {
            Val::Map(map) => {
                // Recursively resolve variable references in maps
                let mut resolved_map = ValIndexMap::default();
                for (key, value) in map.iter() {
                    // Execute boxed FnCall or boxed Value eagerly when found in map values
                    // BUT preserve lazy lambdas without evaluation
                    let resolved_value = if let Val::Box(b) = value {
                        // Check if this is a lazy lambda - if so, preserve it
                        if b.as_any()
                            .downcast_ref::<crate::lang::bytecode::LambdaInfo>()
                            .is_some()
                        {
                            // This is a lazy lambda - preserve it without evaluation
                            value.clone()
                        } else if let Some(fn_call) =
                            b.as_any().downcast_ref::<crate::lang::ast::FnCall>()
                        {
                            // Execute the function call now
                            self.execute_fncall_ast(fn_call)?
                        } else if let Some(ast_node) =
                            b.as_any().downcast_ref::<crate::lang::ast::AstNode>()
                        {
                            match &ast_node.0 {
                                crate::lang::ast::Value::FnCall(fc) => {
                                    self.execute_fncall_ast(fc)?
                                }
                                other => self.convert_ast_value_to_runtime_val(other)?,
                            }
                        } else {
                            self.resolve_variable_references_in_val(value)?
                        }
                    } else {
                        // Default recursive resolution for non-box values
                        self.resolve_variable_references_in_val(value)?
                    };
                    resolved_map.insert(key.clone(), resolved_value);
                }
                Ok(Val::map(resolved_map))
            }
            Val::Vec(vec) => {
                // Recursively resolve variable references in vectors
                let mut resolved_vec = Vec::new();
                for value in vec.iter() {
                    let resolved_value = if let Val::Box(b) = value {
                        // Check if this is a lazy lambda - if so, preserve it
                        if b.as_any()
                            .downcast_ref::<crate::lang::bytecode::LambdaInfo>()
                            .is_some()
                        {
                            // This is a lazy lambda - preserve it without evaluation
                            value.clone()
                        } else if let Some(fn_call) =
                            b.as_any().downcast_ref::<crate::lang::ast::FnCall>()
                        {
                            self.execute_fncall_ast(fn_call)?
                        } else if let Some(ast_node) =
                            b.as_any().downcast_ref::<crate::lang::ast::AstNode>()
                        {
                            match &ast_node.0 {
                                crate::lang::ast::Value::FnCall(fc) => {
                                    self.execute_fncall_ast(fc)?
                                }
                                other => self.convert_ast_value_to_runtime_val(other)?,
                            }
                        } else {
                            self.resolve_variable_references_in_val(value)?
                        }
                    } else {
                        self.resolve_variable_references_in_val(value)?
                    };
                    resolved_vec.push(resolved_value);
                }
                Ok(Val::vec(resolved_vec))
            }
            _ => Ok(val.clone()),
        }
    }

    /// Execute an AST-level function call directly to a runtime Val
    fn execute_fncall_ast(&mut self, fn_call: &crate::lang::ast::FnCall) -> VmResult<Val> {
        // Resolve the function reference from the AST Value
        let func_name = match fn_call.function.as_ref() {
            crate::lang::ast::Value::Ref(crate::lang::ast::Ref::Var(var_ref)) => {
                var_ref.var.sym.name().to_string()
            }
            crate::lang::ast::Value::Ref(crate::lang::ast::Ref::Ns(ns_ref)) => {
                if let Some(fname) = &ns_ref.function_name {
                    format!("{}/{}", ns_ref.ns, fname)
                } else {
                    return Err(VmError::runtime(
                        "Qualified reference missing function name".to_string(),
                    ));
                }
            }
            crate::lang::ast::Value::Val(Val::Str(name), _) => (**name).to_owned(),
            other => {
                return Err(VmError::runtime(format!(
                    "Unsupported function spec in boxed FnCall: {:?}",
                    other
                )));
            }
        };

        // Evaluate arguments (they are AST FnCallArg values)
        let mut arg_vals: Vec<Val> = Vec::with_capacity(fn_call.args.len());
        for arg in &fn_call.args {
            let v = self.convert_ast_value_to_runtime_val(&arg.value)?;
            arg_vals.push(v);
        }

        // Debug: log function name and argument types/values
        tracing::trace!(
            "AST FnCall dispatch: function='{}', args={:?}",
            func_name,
            arg_vals
        );

        // Dispatch to function
        if func_name.starts_with("::") && func_name.contains('/') {
            self.execute_function_call_by_qualified_name(&func_name, &arg_vals)
        } else {
            self.execute_function_call_by_name(&func_name, &arg_vals)
        }
    }

    /// Look up a qualified variable (immutable version for use in access_property)
    fn lookup_qualified_variable_immutable(&self, qualified_name: &str) -> Option<Val> {
        // Expect format ::namespace::path/var
        let stripped = qualified_name.trim_start_matches("::");
        if stripped.contains('/')
            && let Some((namespace_path, var_name)) = stripped.rsplit_once('/')
        {
            let full_namespace = format!("::{}", namespace_path);

            // Only try runtime namespace variables (no AST fallback to avoid mutability)
            if let Some(ns_map) = self.namespace_variables.get(&full_namespace)
                && let Some(val) = ns_map.get(var_name)
            {
                return Some(val.clone());
            }
        }

        None
    }

    fn get_register(&self, reg_id: RegisterId) -> VmResult<&Val> {
        let idx = self.register_base + reg_id as usize;
        let value = self
            .registers
            .get(idx)
            .ok_or(VmError::InvalidRegister(reg_id))?;
        #[cfg(debug_assertions)]
        if let Val::Box(boxed) = value
            && boxed.as_any().is::<MovedOut>()
        {
            return Err(VmError::runtime(format!(
                "internal error: register {} was read after its value was moved out",
                reg_id
            )));
        }
        Ok(value)
    }

    /// Move a register's value out, leaving Null. A write to the value it
    /// returns copies a collection only if something else still holds it.
    fn take_register(&mut self, reg_id: RegisterId) -> VmResult<Val> {
        self.get_register(reg_id)?;
        let idx = self.register_base + reg_id as usize;
        Ok(std::mem::replace(&mut self.registers[idx], Val::Null))
    }

    /// Take the part at `key` out of the object in register `object` (see
    /// [`take_part_of`]).
    fn take_part(&mut self, object: RegisterId, key: &Val) -> Option<Val> {
        let slot = self
            .registers
            .get_mut(self.register_base + object as usize)?;
        take_part_of(slot, key)
    }

    /// Read a register for the last time when its instruction's plan entry
    /// says so (`dead`): the value is moved out. Otherwise a copy.
    fn consume_register(&mut self, reg_id: RegisterId, dead: bool) -> VmResult<Val> {
        if !dead {
            return self.get_register(reg_id).cloned();
        }
        self.get_register(reg_id)?;
        let idx = self.register_base + reg_id as usize;
        Ok(std::mem::replace(&mut self.registers[idx], moved_out()))
    }

    /// The values of `count` consecutive registers from `start`: a call's
    /// arguments or a literal's elements. They are moved out when the plan
    /// marks the whole range dead (`moves::flag::RANGE`), so the Vec
    /// returned is then their only holder.
    fn consume_registers(
        &mut self,
        start: RegisterId,
        count: usize,
        moves: u8,
    ) -> VmResult<Vec<Val>> {
        let dead = moves & flag::RANGE != 0;
        let mut values = Vec::with_capacity(count);
        for offset in 0..count {
            values.push(self.consume_register(start + offset as RegisterId, dead)?);
        }
        Ok(values)
    }

    /// Give up the single-register operands `instruction` was the last to
    /// read, after it has run. The handlers of calls and literals move
    /// their operand ranges out themselves, before they run.
    #[inline]
    fn release_operands(&mut self, instruction: &Instruction, moves: u8) {
        if moves & (flag::FIRST | flag::SECOND | flag::THIRD) == 0 {
            return;
        }
        let Some(operands) = crate::lang::moves::operands(instruction) else {
            return;
        };
        for (position, register) in operands.reads.iter().enumerate() {
            if moves & (1 << position) != 0
                && let Some(slot) =
                    register.and_then(|id| self.registers.get_mut(self.register_base + id as usize))
            {
                *slot = moved_out();
            }
        }
    }

    fn set_register(&mut self, reg_id: RegisterId, value: Val) -> VmResult<()> {
        let idx = self.register_base + reg_id as usize;
        if idx >= self.registers.len() {
            self.registers.resize(idx + 1, Val::Null);
        }

        self.registers[idx] = value;
        // Instrumentation: track peak registers length
        if self.registers.len() > self.peak_registers_len {
            self.peak_registers_len = self.registers.len();
        }
        Ok(())
    }

    /// Ensure the VM has at least the specified number of registers
    fn ensure_register_capacity(&mut self, capacity: usize) {
        if self.registers.len() < capacity {
            self.registers.resize(capacity, Val::Null);
            // Instrumentation: track peak registers length
            if self.registers.len() > self.peak_registers_len {
                self.peak_registers_len = self.registers.len();
            }
        }
    }

    fn add_values(&self, left: &Val, right: &Val) -> VmResult<Val> {
        // Leverage Hot's native math operations through hotlib
        use crate::lang::hot::math;

        match math::add(&[left.clone(), right.clone()]) {
            crate::lang::hot::r#type::HotResult::Ok(result) => Ok(result),
            crate::lang::hot::r#type::HotResult::Err(error) => {
                Err(VmError::runtime(format!("Addition failed: {}", error)))
            }
        }
    }

    /// Get a constant value from the constant pool
    fn get_constant(&self, constant_id: ConstantId) -> VmResult<Val> {
        let constant = self
            .program
            .constants
            .get(constant_id as usize)
            .ok_or(VmError::InvalidConstant(constant_id))?;

        match constant {
            Constant::Val(v) => Ok(v.clone()),
            Constant::StringRef(s) => Ok(Val::from(Arc::clone(s))),
            Constant::FunctionRef(s) => Ok(Val::from(Arc::clone(s))),
            Constant::TypeRef(s) => Ok(Val::from(Arc::clone(s))),
            Constant::VariantTypeRef(type_ref) => Ok(Val::from(type_ref.name.as_str())),
        }
    }

    /// Get a constant as a string (for variable names, etc.)
    fn get_constant_string(&self, constant_id: ConstantId) -> VmResult<Arc<str>> {
        let constant = self
            .program
            .constants
            .get(constant_id as usize)
            .ok_or(VmError::InvalidConstant(constant_id))?;

        match constant {
            Constant::Val(Val::Str(s)) => {
                tracing::trace!("VM: Resolved constant ID {} to string '{}'", constant_id, s);
                Ok(s.to_arc())
            }
            Constant::StringRef(s) => {
                tracing::trace!(
                    "VM: Resolved constant ID {} to StringRef '{}'",
                    constant_id,
                    s
                );
                Ok(Arc::clone(s))
            }
            Constant::FunctionRef(s) => {
                tracing::trace!(
                    "VM: Resolved constant ID {} to FunctionRef '{}'",
                    constant_id,
                    s
                );
                Ok(Arc::clone(s))
            }
            _ => {
                tracing::error!(
                    "VM: Expected string constant at ID {}, but found: {:?}",
                    constant_id,
                    constant
                );
                Err(VmError::runtime("Expected string constant".to_string()))
            }
        }
    }

    /// Recursively construct a typed object from raw data.
    /// type_info format: {
    ///   $type: "TypeName",
    ///   $fields: {field_name: {$type: "FieldType", ...}, ...},
    ///   $checks: {field_name: [kinds, item_kinds, key_kinds, spec], ...},
    ///   $base: [kinds, item_kinds, key_kinds, spec],  // What a type over a built-in one holds
    ///   $required: ["field1", "field2", ...],
    ///   $all_fields: ["field1", "field2", ...]
    /// }
    ///
    /// For nested type references (type_info with only $type, no $fields/$required),
    /// this method calls the nested type's constructor function to perform validation.
    ///
    /// Returns Result.Err if required fields are missing or data doesn't match expected structure.
    pub fn construct_typed_recursive(&mut self, data: &Val, type_info: &Val) -> VmResult<Val> {
        let type_info_map = match type_info {
            Val::Map(m) => m,
            _ => {
                // Not a type info map - return data as-is
                return Ok(data.clone());
            }
        };
        // A type info has a handful of keys: finding one by its text costs
        // less than hashing it.
        let info = |key: &str| crate::val::str_entry(type_info_map, key);

        // Null short-circuit for nullable field coercion: if the
        // compiler tagged this field as `$optional` (i.e. declared as
        // `T?` on a struct field) and the supplied value is `null`,
        // preserve raw `Val::Null` instead of wrapping it in a typed
        // shell like `{$type: "::hot::type/Fn", $val: null}`. Without
        // this guard, `is-null` / `is-some` / pattern matches lie
        // about a field that was explicitly assigned `null`, because
        // the outer value becomes a `Map` rather than a `Null`.
        // Top-level constructor calls (e.g. `MyType()`) are unaffected
        // because they carry `$all_fields` / `$fields` / `$required`,
        // not `$optional`.
        if matches!(data, Val::Null) && matches!(info("$optional"), Some(Val::Bool(true))) {
            return Ok(Val::Null);
        }

        if let Some(Val::Vec(members)) = info("$union") {
            return self.construct_union_typed(data, members);
        }

        let checked;
        let data = if let Some(spec) = info("$check") {
            checked = self.execute_check_constraint(data.clone(), spec, false)?;
            if checked.is_err() {
                return Ok(checked);
            }
            &checked
        } else {
            data
        };

        // Get the type name. What is built shares the text of its tag.
        let (type_tag, type_name) = match info("$type") {
            Some(tag @ Val::Str(name)) => (tag, &**name),
            _ => {
                // No type info - return data as-is
                return Ok(data.clone());
            }
        };

        // Check if it's a builtin type (no construction needed)
        // BUT: Vec with $item_type and Map with $value_type need special
        // handling for nested custom types
        let has_item_type = info("$item_type").is_some();
        let value_type = info("$value_type");
        if Self::is_builtin_type(type_name) && !has_item_type && value_type.is_none() {
            return Ok(data.clone());
        }

        if has_item_type || value_type.is_some() {
            if self
                .built_cache
                .holds(data, type_info, built::contents_are_built)
            {
                return Ok(data.clone());
            }
            if let Some(given) = Self::err_in_contents(data, type_info) {
                return Ok(given.clone());
            }
        }

        if type_name == "Map"
            && let Some(value_type) = value_type
        {
            return self.construct_map_values(data, value_type);
        }

        // Handle Vec with custom item type: process each item through its constructor
        if type_name == "Vec" && has_item_type {
            if let Val::Vec(vec) = data {
                let item_type_info = match info("$item_type") {
                    Some(v) => v,
                    None => {
                        // contains_key said yes a moment ago; if we land here the
                        // map shape is broken — return data unchanged rather than
                        // panicking the worker.
                        return Ok(data.clone());
                    }
                };
                let mut built = built::BuiltTags::of(item_type_info);
                let mut new_vec = Vec::with_capacity(vec.len());
                for (idx, item) in vec.iter().enumerate() {
                    if built.as_mut().is_some_and(|built| built.take(item)) {
                        new_vec.push(item.clone());
                        continue;
                    }
                    let result = self.construct_typed_recursive(item, item_type_info)?;

                    // Check if item construction returned an error
                    if result.is_err() {
                        let step = Val::Int(idx as i64);
                        return Ok(Self::constraint_error_within(&result, step.clone(), None)
                            .unwrap_or_else(|| {
                                self.constructor_refusal("Vec", &result, item, step)
                            }));
                    }
                    new_vec.push(result);
                }
                return Ok(Val::vec(new_vec));
            } else {
                // Not a Vec - return as-is
                return Ok(data.clone());
            }
        }

        // Check if this is a nested type reference (has only $type, no $fields/$required/$all_fields)
        // In this case, we call the nested type's constructor function
        // Note: $all_fields indicates a top-level type_info from the compiler, not a nested reference
        let has_fields = info("$fields").is_some();
        let has_required = info("$required").is_some();
        let has_all_fields = info("$all_fields").is_some();

        let is_nested_reference =
            !has_fields && !has_required && !has_all_fields && type_name.starts_with("::");

        if is_nested_reference {
            // This is a reference to another custom type - call its constructor
            // If data is already typed with matching type (or enum variant), return as-is
            if let Val::Map(m) = data
                && let Some(existing_type) = crate::val::hot_tag(m)
            {
                let existing = existing_type;
                // Exact match (e.g., "::ns/Type" == "::ns/Type")
                // OR enum variant match (e.g., "::ns/Type.Variant" starts with "::ns/Type.")
                if existing == type_name || existing.starts_with(&format!("{}.", type_name)) {
                    return Ok(data.clone());
                }

                // Implicit coercion via a registered arrow. This is what makes
                // `Vec<Geom> [Triangle({...}), Square({...})]` work when
                // `Triangle -> Geom.Tri` and `Square -> Geom.Sq` are in scope:
                // construct_typed_recursive sees the Vec wants `Geom`, the
                // element is a tagged Triangle, and rather than failing variant
                // inference we look up the arrow and call it.
                if let Some(coerced) = self.coerce_tagged_via_arrow(data, existing, type_name)? {
                    return Ok(coerced);
                }

                // A record or variant of another type is no value of this
                // one: its fields aren't copied across under a new tag.
                if self.refuses_foreign_tag(type_name, existing) {
                    return Ok(self.constructor_mismatch(type_name, data));
                }
            }

            // Check if this type has a direct constructor (struct types do)
            let has_direct_constructor = self.function_mapping.contains_key(type_name)
                || self
                    .function_mapping
                    .contains_key(&format!("{}/1", type_name));

            // An enum reads back what `untype` makes of its variants.
            if !has_direct_constructor
                && let Some(rebuilt) = self.rebuild_variant(data, type_name)?
            {
                return Ok(rebuilt);
            }

            // Non-map data (strings, numbers, etc.) goes through a constructor
            // declared for its type, as `Type(data)` would: a time type parses
            // a Str. The constructor of a record, an enum or a type over a
            // built-in one decides what else it takes. Otherwise it is just
            // wrapped with $type/$val, since a one-argument constructor need
            // not convert (`Uuid(7)` makes a new id).
            if !matches!(data, Val::Map(_)) {
                let typed_key = format!("{}/1:{}", type_name, self.get_val_type_name(data));
                let constructed = matches!(info("$constructed"), Some(Val::Bool(true)));
                if self.function_mapping.contains_key(&typed_key)
                    || (constructed && has_direct_constructor)
                {
                    return self.construct_by_name(type_name, data);
                }
                if constructed {
                    return Ok(self.constructor_mismatch(type_name, data));
                }
                let mut result_map = ValIndexMap::default();
                result_map.insert(static_key!("$type").clone(), type_tag.clone());
                result_map.insert(static_key!("$val").clone(), data.clone());
                return Ok(Val::map(result_map));
            }

            if has_direct_constructor {
                // Call the struct type's constructor
                return self.construct_by_name(type_name, data);
            }

            // No direct constructor - try enum variant inference
            let variant_prefix = format!("{}.", type_name);
            let variants = self.payload_variants(type_name);

            if !variants.is_empty() {
                tracing::trace!(
                    "VM: Found {} enum variants for {}: {:?}",
                    variants.len(),
                    type_name,
                    variants
                );

                // Try each variant constructor with the data
                // Track: (variant_name, constructed_value, error_count)
                let mut successful_constructions: Vec<(String, Val)> = Vec::new();

                for variant_constructor in &variants {
                    // Variant constructors now use ConstructTyped internally, which validates
                    // through the associated type's constructor. So we just call the variant
                    // constructor directly and check if it returns an error.
                    // One that halts isn't a match either.
                    let built = self.attempt(|vm| {
                        vm.execute_function_call_by_qualified_name(
                            variant_constructor,
                            std::slice::from_ref(data),
                        )
                    })?;
                    if let Some(result) = built.filter(|result| !result.is_err()) {
                        let variant_name = variant_constructor[variant_prefix.len()..].to_string();
                        successful_constructions.push((variant_name, result));
                    }
                }

                // A closed enum has no value but its variants. An open one
                // may have variants this program doesn't know, so a Map it
                // can't place stays as it is, for a `_` arm.
                let closed = matches!(info("$closed"), Some(Val::Bool(true)));
                match successful_constructions.len() {
                    0 => {
                        tracing::trace!("VM: No enum variant matched for {}", type_name);
                        if closed {
                            return Ok(self.constructor_mismatch(type_name, data));
                        }
                        return Ok(data.clone());
                    }
                    1 => {
                        // Unique match - use it. The `len() == 1` arm guarantees
                        // exactly one element; we still match instead of unwrap so a
                        // future refactor of this control flow can't trip a panic.
                        let Some((variant_name, constructed)) =
                            successful_constructions.into_iter().next()
                        else {
                            return Ok(data.clone());
                        };
                        tracing::trace!(
                            "VM: Inferred enum variant {}.{} from successful construction",
                            type_name,
                            variant_name
                        );
                        return Ok(constructed);
                    }
                    _ => {
                        tracing::trace!(
                            "VM: Ambiguous enum variant match for {} ({} matched)",
                            type_name,
                            successful_constructions.len()
                        );
                        if closed {
                            return Ok(self.constructor_ambiguity(type_name, data));
                        }
                        return Ok(data.clone());
                    }
                }
            }

            // Not an enum and no direct constructor - try anyway (might be defined elsewhere)
            tracing::trace!(
                "VM: construct_typed_recursive calling nested constructor '{}' for nested type",
                type_name
            );
            return self.construct_by_name(type_name, data);
        }

        if let Some(built) = self.construct_enum_alias(data, type_name)? {
            return Ok(built);
        }

        // `T(value)` where `value` carries another type's tag runs a
        // declared `Source -> T` arrow instead of copying fields across:
        // the arrow is the author's statement of how to build a T from it.
        if let Val::Map(m) = data
            && let Some(existing) = crate::val::hot_tag(m)
            && existing != type_name
            && !existing.starts_with(&format!("{}.", type_name))
            && let Some(coerced) = self.coerce_tagged_via_arrow(data, existing, type_name)?
        {
            return Ok(coerced);
        }
        if let Val::Map(m) = data
            && let Some(existing) = crate::val::hot_tag(m)
            && self.refuses_foreign_tag(type_name, existing)
        {
            return Ok(self.constructor_mismatch(type_name, data));
        }

        // A type over a built-in one holds a value of it: another such
        // type's value gives the value it holds. A record or a variant is
        // checked as it is, and fails a built-in base.
        if let Some(check) = info("$base") {
            let held = self.newtype_inner(data).unwrap_or(data);
            let value = match self.check_declared_base(held, check, type_name)? {
                Ok(value) => value,
                Err(error) => return Ok(error),
            };
            let value = match info("$contents") {
                Some(contents) => {
                    let built = self.construct_typed_recursive(&value, contents)?;
                    if built.is_err() {
                        let error = Self::constraint_error_of(&built, type_name);
                        return Ok(error.unwrap_or(built));
                    }
                    // A type this one is declared over tags what it builds.
                    match &built {
                        Val::Map(m) if crate::val::tagged_type_name(m).is_some() => {
                            m.get(static_key!("$val")).cloned().unwrap_or(Val::Null)
                        }
                        _ => built,
                    }
                }
                None => value,
            };
            // A refinement's value stays plain, whatever it holds.
            if info("$plain").is_some() {
                return Ok(value);
            }
            return Ok(Val::map_from_iter([
                (static_key!("$type").clone(), type_tag.clone()),
                (static_key!("$val").clone(), value),
            ]));
        }

        // A union of declared types is structural: its constructor checks a
        // value against the members and returns a member's value, never one
        // tagged with the union's name. A type over `Any` holds the value as
        // it's given, tags included. (A type over a built-in one, with its
        // `$base`, was built above.)
        match self.program.resolved_type_kind(type_name) {
            Some(crate::lang::bytecode::TypeKind::Union { .. }) => {
                if let Some(constructed) = self.construct_declared_union(data, type_name)? {
                    return Ok(constructed);
                }
            }
            Some(crate::lang::bytecode::TypeKind::Newtype { base }) if base.trim() == "Any" => {
                if let Val::Map(m) = data
                    && crate::val::hot_tag(m) == Some(type_name)
                {
                    return Ok(data.clone());
                }
                return Ok(Val::map_from_iter([
                    (static_key!("$type").clone(), type_tag.clone()),
                    (static_key!("$val").clone(), data.clone()),
                ]));
            }
            _ => {}
        }

        // No declared fields: a type that may wrap a single value
        let has_declared_fields =
            matches!(info("$all_fields"), Some(Val::Vec(fields)) if !fields.is_empty());

        // Get field type definitions (if any)
        let field_types = info("$fields").and_then(|v| match v {
            Val::Map(m) => Some(m.as_ref()),
            _ => None,
        });

        // Get the checks of built-in field annotations (if any)
        let field_checks = info("$checks").and_then(|v| match v {
            Val::Map(m) => Some(m.as_ref()),
            _ => None,
        });

        // Handle newtypes (types with no fields that wrap a single value)
        // If $all_fields is empty and data is not a map, just wrap with $type/$val
        if !has_declared_fields && !matches!(data, Val::Map(_)) {
            let mut result_map = ValIndexMap::default();
            result_map.insert(static_key!("$type").clone(), type_tag.clone());
            result_map.insert(static_key!("$val").clone(), data.clone());
            return Ok(Val::map(result_map));
        }

        // If data is already typed (has $type), extract its $val for reconstruction
        let raw_data = match data {
            Val::Map(m) if crate::val::hot_tag(m).is_some() => {
                m.get(static_key!("$val")).cloned().unwrap_or(data.clone())
            }
            _ => data.clone(),
        };

        // Process the data based on its type
        let processed_val = match &raw_data {
            Val::Map(data_map) => {
                // Validate required fields are present
                let mut missing_fields = Vec::new();
                if let Some(Val::Vec(required_fields)) = info("$required") {
                    for required_field in required_fields.iter() {
                        if let Val::Str(name) = required_field
                            && crate::val::str_entry(data_map, name).is_none()
                        {
                            missing_fields.push((**name).to_string());
                        }
                    }
                }

                if !missing_fields.is_empty() {
                    return Ok(self.constructor_missing(type_name, &raw_data, missing_fields));
                }

                // For map data, recursively construct typed fields. The map
                // is copied for the first one that isn't stored as given.
                let mut fields = Arc::clone(data_map);

                for (index, (key, value)) in data_map.iter().enumerate() {
                    if !matches!(key, Val::Str(_)) {
                        continue;
                    }

                    let field_check =
                        field_checks.and_then(|checks| crate::val::map_entry(checks, key));
                    let field_type =
                        field_types.and_then(|types| crate::val::map_entry(types, key));

                    if self.stores_as_given(value, field_check, field_type) {
                        continue;
                    }

                    // A field that doesn't hold a Result takes an Ok by its
                    // value, as a parameter does. An Err is no such field's
                    // value: it stops the construction as itself, and isn't
                    // read as the data it carries.
                    let consumes = field_check.is_some()
                        || field_type.is_some_and(|field_type| {
                            !Self::type_info_preserves_result_values(field_type)
                        });
                    if consumes && value.is_err() {
                        return Ok(value.clone());
                    }
                    let held;
                    let value = if consumes && value.is_ok() {
                        held = self.unwrap_result_if_ok(value)?;
                        &held
                    } else {
                        value
                    };
                    if let Some(given) =
                        field_type.and_then(|field_type| Self::err_in_contents(value, field_type))
                    {
                        return Ok(given.clone());
                    }

                    // A built-in annotation checks the value, exact numeric
                    // conversions included.
                    let checked_value = match field_check {
                        Some(check) => match self.check_field(value, check, key, type_name)? {
                            Ok(checked) => Some(checked),
                            Err(error) => return Ok(error),
                        },
                        None => None,
                    };
                    let value = checked_value.as_ref().unwrap_or(value);

                    // Check if this field has a type definition
                    let processed_value = if let Some(field_type_info) = field_type {
                        // Recursively construct the field value
                        let result = self.construct_typed_recursive(value, field_type_info)?;

                        // Check if nested construction returned an error
                        if result.is_err()
                            && !Self::type_info_preserves_result_values(field_type_info)
                        {
                            return Ok(Self::constraint_error_within(
                                &result,
                                key.clone(),
                                Some(type_name),
                            )
                            .unwrap_or_else(|| {
                                self.constructor_refusal(type_name, &result, value, key.clone())
                            }));
                        }
                        result
                    } else {
                        value.clone()
                    };

                    if let Some((_, field)) = Arc::make_mut(&mut fields).get_index_mut(index) {
                        *field = processed_value;
                    }
                }

                Val::Map(fields)
            }
            Val::Vec(_) if has_declared_fields => {
                return Ok(self.constructor_mismatch(type_name, &raw_data));
            }
            Val::Vec(vec) => {
                // For vector data, check if we have item type info
                let item_type_info = info("$item_type");

                if let Some(item_info) = item_type_info {
                    // Recursively construct each item
                    let mut new_vec = Vec::new();
                    for (idx, item) in vec.iter().enumerate() {
                        let result = self.construct_typed_recursive(item, item_info)?;

                        // Check if item construction returned an error
                        if result.is_err() {
                            let step = Val::Int(idx as i64);
                            return Ok(Self::constraint_error_within(
                                &result,
                                step.clone(),
                                Some(type_name),
                            )
                            .unwrap_or_else(|| {
                                self.constructor_refusal(type_name, &result, item, step)
                            }));
                        }
                        new_vec.push(result);
                    }
                    Val::vec(new_vec)
                } else {
                    raw_data.clone()
                }
            }
            // Expected a map for struct type construction
            _ => return Ok(self.constructor_mismatch(type_name, &raw_data)),
        };

        // Wrap in typed structure: {$type: "...", $val: processed_val}
        let mut result_map = ValIndexMap::default();
        result_map.insert(static_key!("$type").clone(), type_tag.clone());
        result_map.insert(static_key!("$val").clone(), processed_val);

        Ok(Val::map(result_map))
    }

    /// The constructors of the enum `type_name`'s variants that hold a value,
    /// or none when it is no enum.
    fn payload_variants(&self, type_name: &str) -> Vec<String> {
        use crate::lang::bytecode::TypeKind;
        let type_meta = &self.program.type_meta;
        let Some(TypeKind::Enum { variants }) = type_meta.get(type_name).map(|meta| &meta.kind)
        else {
            return Vec::new();
        };
        variants
            .iter()
            .map(|variant| format!("{type_name}.{variant}"))
            .filter(|constructor| {
                !matches!(
                    type_meta.get(constructor.as_str()).map(|meta| &meta.kind),
                    Some(TypeKind::Variant { payload: None, .. })
                )
            })
            .collect()
    }

    /// Run `trial`, whose halt only says that it didn't work out: `None`.
    /// It halts in a failure state of its own. This VM's keeps what it had,
    /// so nothing that reads it later takes the trial's halt for the run's.
    /// A cancellation is the run's, and stays one.
    fn attempt<T>(&mut self, trial: impl FnOnce(&mut Self) -> VmResult<T>) -> VmResult<Option<T>> {
        let kept = std::mem::take(&mut self.failure_state);
        let result = trial(self);
        let halted = self.has_failed();
        self.failure_state = kept;
        match result {
            Err(error) if self.has_cancelled() => Err(error),
            Ok(value) if !halted => Ok(Some(value)),
            _ => Ok(None),
        }
    }

    /// `U(value)` for a union `U` with a declared member: the value itself
    /// when it's already one of the members (`U(A(a: 1))` stays an `A`),
    /// else the one declared member whose constructor builds it. `None` for
    /// any other type, which its own constructor builds.
    fn construct_declared_union(&mut self, data: &Val, type_name: &str) -> VmResult<Option<Val>> {
        let members = match self.program.resolved_type_kind(type_name) {
            Some(crate::lang::bytecode::TypeKind::Union { members })
                if members
                    .iter()
                    .any(|member| self.program.type_meta.contains_key(member.as_str())) =>
            {
                members.clone()
            }
            _ => return Ok(None),
        };
        if self.value_is_of_type(data, type_name)? {
            return Ok(Some(data.clone()));
        }
        let mut built = Vec::new();
        let mut failure = None;
        for member in &members {
            if !self.program.type_meta.contains_key(member.as_str()) {
                continue;
            }
            let reference = self.member_type_reference(member);
            let constructed = self.construct_typed_recursive(data, &reference)?;
            if constructed.is_err() {
                failure.get_or_insert(constructed);
            } else {
                built.push(constructed);
            }
        }
        if built.is_empty()
            && let Some(converted) = Self::convert_to_builtin_member(data, &members)
        {
            return Ok(Some(converted));
        }
        Ok(Some(match built.len() {
            1 => built.remove(0),
            0 => match failure {
                // One declared member: its own refusal says why.
                Some(error) if members.len() == 1 => error,
                _ => self.constructor_mismatch(type_name, data),
            },
            _ => self.union_ambiguity(type_name, data),
        }))
    }

    /// `P(value)` for `P type Op`, an enum's other name: what a field of the
    /// type it names would hold. `None` for any other type.
    fn construct_enum_alias(&mut self, data: &Val, type_name: &str) -> VmResult<Option<Val>> {
        use crate::lang::bytecode::TypeKind;
        let Some(TypeKind::Alias { target }) =
            self.program.type_meta.get(type_name).map(|meta| &meta.kind)
        else {
            return Ok(None);
        };
        if !matches!(
            self.program.resolved_type_kind(target),
            Some(TypeKind::Enum { .. })
        ) {
            return Ok(None);
        }
        let reference = self.member_type_reference(target);
        self.construct_typed_recursive(data, &reference).map(Some)
    }

    /// The reference a field of the declared type `member` holds, as the
    /// compiler builds it (`build_custom_type_info`): a record, an enum and a
    /// type over a built-in one come only from their constructors
    /// (`$constructed`), so a value none of them takes isn't wrapped under
    /// their tag, and a closed enum has no values but its variants (`$closed`).
    fn member_type_reference(&self, member: &str) -> Val {
        use crate::lang::bytecode::TypeKind;
        // An alias with no `where` of its own (`EA type E`) builds what the
        // type it names does, and is open or closed as that type is.
        let mut member = member;
        for _ in 0..32 {
            match self.program.type_meta.get(member) {
                Some(meta) if !meta.refined => match &meta.kind {
                    TypeKind::Alias { target }
                        if self.program.type_meta.contains_key(target.as_str()) =>
                    {
                        member = target;
                    }
                    _ => break,
                },
                _ => break,
            }
        }
        let meta = self.program.type_meta.get(member);
        // Only a type over `Any` or `Fn` with no `where` wraps whatever it
        // is given; every other declared member's constructor decides what
        // it takes: a nested union (`AB` in `AB | Str`) doesn't wrap 42.
        let constructed = meta.is_some_and(|meta| match &meta.kind {
            TypeKind::Newtype { base } => {
                let base = base.trim();
                meta.refined || (base != "Any" && base != "Fn" && !base.starts_with("Fn<"))
            }
            TypeKind::Alias { .. } => meta.refined,
            _ => true,
        });
        let closed = matches!(meta.map(|meta| &meta.kind), Some(TypeKind::Enum { .. }))
            && meta.is_some_and(|meta| !meta.open);
        let mut reference = ValIndexMap::default();
        if constructed {
            reference.insert(static_key!("$constructed").clone(), Val::Bool(true));
        }
        if closed {
            reference.insert(static_key!("$closed").clone(), Val::Bool(true));
        }
        reference.insert(static_key!("$type").clone(), Val::from(member));
        Val::map(reference)
    }

    /// `data` converted to a built-in numeric member of a union, as a
    /// parameter of that type converts it: an Int to `Dec`, a whole Dec to
    /// `Int`.
    fn convert_to_builtin_member(data: &Val, members: &[String]) -> Option<Val> {
        members
            .iter()
            .flat_map(|member| split_top_level(member, '|'))
            .find_map(|member| exact_number_for_param(data, short_type_name(member.trim())))
    }

    /// Whether a record or enum type must refuse a value tagged `existing`:
    /// a record or variant of another type (a variant of another enum, for an
    /// enum), which no constructor of `type_name` is declared to take. The
    /// caller has tried a `existing -> type_name` arrow. A type over a
    /// built-in one is read as the value it holds, an `Ok` as its value, and
    /// a variant that holds the record `type_name` as that record.
    fn refuses_foreign_tag(&mut self, type_name: &str, existing: &str) -> bool {
        use crate::lang::bytecode::{TagClass, TypeKind};
        if existing.starts_with("::hot::type/Result.") {
            return false;
        }
        let target = self.program.canonical_type_name(type_name);
        let tag = self.program.canonical_type_name(existing);
        if tag == target
            || tag
                .strip_prefix(target.as_str())
                .is_some_and(|rest| rest.starts_with('.'))
            || self.program.variant_holds_struct(existing, &target)
        {
            return false;
        }
        let foreign = matches!(
            (
                self.program.tag_class(existing),
                self.program.resolved_type_kind(type_name),
            ),
            (TagClass::Record, Some(TypeKind::Struct { .. }))
                | (
                    TagClass::Variant,
                    Some(TypeKind::Struct { .. } | TypeKind::Enum { .. })
                )
        );
        foreign && !self.has_constructor_taking(type_name, existing)
    }

    /// Whether `type_name` has a one-argument constructor declared to take a
    /// value of the type `existing` (or of its enum). The declared type is
    /// resolved in the constructor's namespace: a same-named type of another
    /// namespace is a different type.
    fn has_constructor_taking(&mut self, type_name: &str, existing: &str) -> bool {
        let prefix = format!("{type_name}/1:");
        let order = self.sorted_key_indices();
        let key_at = |i: usize| self.function_mapping.get_index(i);
        let start = order
            .partition_point(|&i| key_at(i).is_some_and(|(key, _)| key.as_str() < prefix.as_str()));
        // Keys with this prefix are contiguous in sorted order.
        let declared: Vec<(FunctionId, String)> = order[start..]
            .iter()
            .map_while(|&i| {
                let (key, &id) = key_at(i)?;
                Some((id, key.strip_prefix(prefix.as_str())?.to_string()))
            })
            .collect();
        declared.into_iter().any(|(id, declared)| {
            let Some(namespace) = self
                .program
                .functions
                .get(id as usize)
                .map(|info| info.namespace.clone())
            else {
                return false;
            };
            split_top_level(&declared, '|').into_iter().any(|member| {
                let member = member.trim().trim_end_matches('?');
                let member = member.split('<').next().unwrap_or(member).trim();
                !matches!(member, "Map" | "Any")
                    && declared_type_matches(
                        &self.resolved_param_type_path(&namespace, member),
                        existing,
                    )
            })
        })
    }

    /// Whether a record's field stores `value` as it is given: its `$checks`
    /// entry passes it, and its type info has nothing in it to build or to
    /// refuse. `false` leaves the answer to the check and the construction.
    fn stores_as_given(
        &mut self,
        value: &Val,
        field_check: Option<&Val>,
        field_type: Option<&Val>,
    ) -> bool {
        field_check.is_none_or(|check| self.passes_field_check(value, check))
            && field_type.is_none_or(|field_type| {
                built::is_built(value, field_type)
                    || !built::has_check(field_type)
                        && self
                            .built_cache
                            .holds(value, field_type, built::contents_are_built)
            })
    }

    /// The first Err among the items of a `Vec<T>` or values of a `Map<K, V>`
    /// that `type_info` builds, at any depth. An Err is no `T`: it stops the
    /// construction as itself, and isn't read as the data it carries.
    fn err_in_contents<'a>(data: &'a Val, type_info: &Val) -> Option<&'a Val> {
        if data.is_err() {
            return (!Self::type_info_preserves_result_values(type_info)).then_some(data);
        }
        let Val::Map(info) = type_info else {
            return None;
        };
        match data {
            Val::Vec(items) => {
                let item_type = info.get(static_key!("$item_type"))?;
                items
                    .iter()
                    .find_map(|item| Self::err_in_contents(item, item_type))
            }
            Val::Map(entries) if crate::val::tagged_type_name(entries).is_none() => {
                let value_type = info.get(static_key!("$value_type"))?;
                entries
                    .values()
                    .find_map(|value| Self::err_in_contents(value, value_type))
            }
            _ => None,
        }
    }

    /// Build each value of a `Map<K, V>` whose `V` is constructed. A tagged
    /// value is already built, and passed its check as a whole.
    fn construct_map_values(&mut self, data: &Val, value_type: &Val) -> VmResult<Val> {
        let Val::Map(entries) = data else {
            return Ok(data.clone());
        };
        if crate::val::tagged_type_name(entries).is_some() {
            return Ok(data.clone());
        }

        let holds_results = Self::type_info_preserves_result_values(value_type);
        let mut known = built::BuiltTags::of(value_type);
        let mut built = ValIndexMap::with_capacity_and_hasher(entries.len(), Default::default());
        for (key, value) in entries.iter() {
            if known.as_mut().is_some_and(|known| known.take(value)) {
                built.insert(key.clone(), value.clone());
                continue;
            }
            let result = self.construct_typed_recursive(value, value_type)?;
            if result.is_err() && !holds_results {
                return Ok(Self::constraint_error_within(&result, key.clone(), None)
                    .unwrap_or_else(|| {
                        self.constructor_refusal("Map", &result, value, key.clone())
                    }));
            }
            built.insert(key.clone(), result);
        }
        Ok(Val::map(built))
    }

    /// A variant of the enum `type_name` from what `untype` makes of one: a
    /// unit variant's name, or a one-entry Map from a variant's name to its
    /// payload. `None` when `data` names no variant of that shape.
    fn rebuild_variant(&mut self, data: &Val, type_name: &str) -> VmResult<Option<Val>> {
        let (variant, payload) = match data {
            Val::Str(variant) => (variant, None),
            Val::Map(entries)
                if entries.len() == 1 && crate::val::tagged_type_name(entries).is_none() =>
            {
                match entries.first() {
                    Some((Val::Str(variant), payload)) => (variant, Some(payload)),
                    _ => return Ok(None),
                }
            }
            _ => return Ok(None),
        };
        let constructor = format!("{type_name}.{variant}");
        let args = payload.map_or(&[][..], std::slice::from_ref);
        if self
            .find_best_function_overload(&constructor, args)
            .is_none()
        {
            return Ok(None);
        }
        self.execute_function_call_by_qualified_name(&constructor, args)
            .map(Some)
    }

    fn construct_union_typed(&mut self, data: &Val, members: &[Val]) -> VmResult<Val> {
        if matches!(data, Val::Null) && members.iter().any(Self::type_info_allows_null) {
            return Ok(Val::Null);
        }

        if let Some(existing_type) = Self::typed_value_type(data)
            && members
                .iter()
                .any(|member| Self::type_info_matches_type(member, existing_type))
        {
            return Ok(data.clone());
        }

        let mut check_failure = None;
        let mut after_records = Vec::new();
        for matched in members.iter().filter(|member| {
            Self::value_matches_builtin_type(data, member)
                || Self::value_matches_literal_type(data, member)
        }) {
            if Self::value_matches_literal_type(data, matched) {
                return Ok(data.clone());
            }
            // Record data is also a Map, so a `Map<K, V>` member waits for
            // the record members: `{name: "x"}` at `Map<Str, Str> | Other`
            // is an `Other`, in either order.
            if matches!(matched.get("$after_records"), Some(Val::Bool(true))) {
                after_records.push(matched);
                continue;
            }
            let constructed = self.construct_typed_recursive(data, matched)?;
            if !constructed.is_err() {
                return Ok(constructed);
            }
            check_failure.get_or_insert(constructed);
        }

        let mut constructed_matches = Vec::new();
        for member in members {
            if Self::is_builtin_type_info(member) || Self::type_info_literal(member).is_some() {
                continue;
            }

            let constructed = self.construct_typed_recursive(data, member)?;
            if !constructed.is_err() && Self::constructed_value_matches_type(&constructed, member) {
                constructed_matches.push(constructed);
            }
        }

        match constructed_matches.len() {
            1 => Ok(constructed_matches.remove(0)),
            0 => {
                // A whole Dec is an Int member's value, as at an `Int` field.
                if let Val::Dec(d) = data
                    && d.floor() == *d
                    && let Ok(n) = d.to_i64()
                    && members.iter().any(|member| {
                        Self::type_info_type_name(member)
                            .and_then(Self::normalized_builtin_type_name)
                            == Some("Int")
                    })
                {
                    return Ok(Val::Int(n));
                }
                for member in after_records {
                    let constructed = self.construct_typed_recursive(data, member)?;
                    if !constructed.is_err() {
                        return Ok(constructed);
                    }
                    check_failure.get_or_insert(constructed);
                }
                Ok(check_failure.unwrap_or_else(|| {
                    self.constructor_mismatch(&Self::format_union_members(members), data)
                }))
            }
            _ => Ok(self.union_ambiguity(&Self::format_union_members(members), data)),
        }
    }

    fn type_info_allows_null(type_info: &Val) -> bool {
        let Val::Map(map) = type_info else {
            return false;
        };

        matches!(map.get(static_key!("$optional")), Some(Val::Bool(true)))
            || matches!(map.get(static_key!("$type")), Some(Val::Str(t)) if Self::normalized_builtin_type_name(t) == Some("Null"))
            || matches!(map.get(static_key!("$literal")), Some(Val::Str(t)) if &**t == "null")
    }

    fn typed_value_type(data: &Val) -> Option<&str> {
        let Val::Map(map) = data else {
            return None;
        };
        crate::val::tagged_type_name(map)
    }

    fn type_info_matches_type(type_info: &Val, existing_type: &str) -> bool {
        let Some(type_name) = Self::type_info_type_name(type_info) else {
            return false;
        };
        existing_type
            .strip_prefix(type_name)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
    }

    fn constructed_value_matches_type(value: &Val, type_info: &Val) -> bool {
        // A refinement's constructor took it, and its value has no tag to read.
        if Self::value_matches_literal_type(value, type_info)
            || matches!(type_info.get("$plain"), Some(Val::Bool(true)))
        {
            return true;
        }

        if Self::value_matches_builtin_type(value, type_info) {
            return true;
        }

        let Some(existing_type) = Self::typed_value_type(value) else {
            return false;
        };
        Self::type_info_matches_type(type_info, existing_type)
    }

    fn value_matches_builtin_type(value: &Val, type_info: &Val) -> bool {
        let Some(type_name) = Self::type_info_type_name(type_info) else {
            return false;
        };

        match Self::normalized_builtin_type_name(type_name) {
            Some("Any") => true,
            Some("Str") => matches!(value, Val::Str(_)),
            Some("Int") => matches!(value, Val::Int(_)),
            Some("Dec") => matches!(value, Val::Dec(_) | Val::Int(_)),
            Some("Bool") => matches!(value, Val::Bool(_)),
            Some("Null") => matches!(value, Val::Null),
            Some("Vec") => matches!(value, Val::Vec(_)),
            Some("Map") => matches!(value, Val::Map(_)),
            Some("Byte") => matches!(value, Val::Byte(_)),
            Some("Bytes") => matches!(value, Val::Bytes(_)),
            _ => false,
        }
    }

    fn normalized_builtin_type_name(type_name: &str) -> Option<&'static str> {
        let normalized = type_name.trim_end_matches('?');
        let short_name = if let Some(hot_type_name) = normalized.strip_prefix("::hot::type/") {
            hot_type_name
        } else if normalized.contains('/') {
            return None;
        } else {
            normalized
        };

        match short_name {
            "Any" => Some("Any"),
            "Str" | "String" => Some("Str"),
            "Int" | "Integer" => Some("Int"),
            "Dec" | "Number" => Some("Dec"),
            "Bool" | "Boolean" => Some("Bool"),
            "Null" => Some("Null"),
            "Vec" => Some("Vec"),
            "Map" => Some("Map"),
            "Byte" => Some("Byte"),
            "Bytes" => Some("Bytes"),
            _ => None,
        }
    }

    fn value_matches_literal_type(value: &Val, type_info: &Val) -> bool {
        let Some(literal) = Self::type_info_literal(type_info) else {
            return false;
        };

        match value {
            Val::Str(s) => {
                crate::lang::ast::str_literal_text(literal).is_some_and(|text| *text == **s)
            }
            Val::Int(i) => literal == i.to_string(),
            Val::Dec(d) => literal == d.to_string(),
            Val::Bool(b) => literal == b.to_string(),
            Val::Null => literal == "null",
            _ => false,
        }
    }

    fn is_builtin_type_info(type_info: &Val) -> bool {
        let Some(type_name) = Self::type_info_type_name(type_info) else {
            return false;
        };
        Self::is_builtin_type(type_name)
    }

    fn type_info_type_name(type_info: &Val) -> Option<&str> {
        let Val::Map(map) = type_info else {
            return None;
        };
        let Some(Val::Str(type_name)) = map.get(static_key!("$type")) else {
            return None;
        };
        Some(type_name)
    }

    fn type_info_literal(type_info: &Val) -> Option<&str> {
        let Val::Map(map) = type_info else {
            return None;
        };
        let Some(Val::Str(literal)) = map.get(static_key!("$literal")) else {
            return None;
        };
        Some(literal)
    }

    fn type_info_preserves_result_values(type_info: &Val) -> bool {
        if let Some(type_name) = Self::type_info_type_name(type_info)
            && Self::normalized_builtin_type_name(type_name) == Some("Any")
        {
            return true;
        }

        let Val::Map(map) = type_info else {
            return false;
        };
        let Some(Val::Vec(members)) = map.get(static_key!("$union")) else {
            return false;
        };
        members.iter().any(Self::type_info_preserves_result_values)
    }

    fn format_union_members(members: &[Val]) -> String {
        members
            .iter()
            .filter_map(|member| {
                Self::type_info_type_name(member)
                    .map(constraints::short_name)
                    .or_else(|| Self::type_info_literal(member))
            })
            .collect::<Vec<_>>()
            .join(" | ")
    }

    /// Check if a type name is a builtin type (doesn't need typed construction)
    fn is_builtin_type(type_name: &str) -> bool {
        Self::normalized_builtin_type_name(type_name).is_some()
    }

    /// Construct a value of the type `type_name` from `data`, as a call of
    /// the type would. A type declared in a body is a variable of that body
    /// bound to a closure when a constructor of its own reads the body's
    /// variables, which a call by the type's name alone would not give it.
    fn construct_by_name(&mut self, type_name: &str, data: &Val) -> VmResult<Val> {
        if let Some((namespace, name)) = type_name.rsplit_once('/')
            && crate::lang::compiler::local_names::is_local_name(name)
            && namespace == self.current_namespace
            && let Some(constructor) = self.local_type_in_reach(name)
            && let Val::Box(boxed) = &constructor
            && boxed.as_any().is::<crate::lang::bytecode::LambdaInfo>()
        {
            return self.call_function_val(&constructor, vec![data.clone()]);
        }
        self.execute_function_call_by_qualified_name(type_name, std::slice::from_ref(data))
    }

    /// What the type `name`, declared in a body, is bound to where the
    /// running code can reach it: in the frames in reach, or in the record
    /// of declarations a closure there holds.
    ///
    /// A value is constructed inside the constructor of the type that has
    /// it as a field, whose frame is a function's: names are not looked up
    /// past it. What called that constructor had its type in reach, and
    /// the types declared beside it, so the search goes on from there.
    fn local_type_in_reach(&self, name: &str) -> Option<Val> {
        use crate::lang::bytecode::FamilyMember;
        let mut start = self.scope_stack.len();
        loop {
            if let Some(value) = self.lookup_from(start, name) {
                return Some(value);
            }
            if let Some((FamilyMember::Declared(value), family)) =
                self.family_member_from(start, name)
            {
                return Some(Self::in_family(value, &family));
            }
            let frame = self.scope_stack[..start]
                .iter()
                .rposition(|scope| scope.call)?;
            let scope = &self.scope_stack[frame];
            let constructs_local_type = scope.is_boundary
                && scope
                    .function
                    .and_then(|id| self.program.functions.get(id as usize))
                    .is_some_and(|info| {
                        crate::lang::compiler::local_names::is_local_name(&info.name)
                    });
            if !constructs_local_type {
                return None;
            }
            start = frame;
        }
    }

    /// Look up a variable in the scope chain (lexical scoping)
    pub fn lookup_variable(&mut self, name: &str) -> VmResult<Val> {
        // Delegate to unified variable lookup to ensure strict, consistent ordering
        self.unified_variable_lookup(name)
    }

    /// The value `LoadVar` reads for `name`.
    ///
    /// A function or type declared in a body is a variable of the call that
    /// declared it. Code that runs where that variable is out of reach (a
    /// closure the call made before the declaration, which has left the
    /// call since, or runs on another VM) finds it in the call's record of
    /// its declarations, which the closure holds (`bytecode::Family`).
    ///
    /// A function the call hasn't declared has no value. Code that reaches
    /// it runs the function registered under the name, in a closure that
    /// reads the variables in reach as they are (`stand_in_closure`): the
    /// call's own while it is live. On another VM than the call's, what the
    /// call handed over to stand in comes first.
    pub(crate) fn load_variable(&mut self, name: &str) -> VmResult<Val> {
        let missing = match self.lookup_variable(name) {
            Ok(value) => return Ok(value),
            Err(missing) => missing,
        };
        if !crate::lang::compiler::local_names::is_local_name(name) {
            return Err(missing);
        }
        use crate::lang::bytecode::FamilyMember;
        let handed = match self.family_member(name) {
            Some((FamilyMember::Declared(value), family)) => {
                return Ok(Self::in_family(value, &family));
            }
            Some((FamilyMember::StandIn(value), family)) => Some(Self::in_family(value, &family)),
            None => None,
        };
        let qualified = format!("{}/{}", self.current_namespace, name);
        if !self.is_registered_function(&qualified) {
            return Err(missing);
        }
        // A function's own closure is in reach of its body wherever it runs.
        let live = self.closure_scope_in_reach(&qualified).is_some() || self.written_in_live_call();
        if let Some(handed) = handed.filter(|_| !live) {
            return Ok(handed);
        }
        Ok(self
            .stand_in_closure(&qualified)
            .unwrap_or_else(|| crate::lang::runtime::function_ref::function_ref(qualified)))
    }

    /// Whether a function is registered under `qualified`. Every signature
    /// is registered under its arity, or under a key that starts with it.
    fn is_registered_function(&self, qualified: &str) -> bool {
        let prefix = format!("{qualified}/");
        (0..=4).any(|arity| {
            self.function_mapping
                .contains_key(&format!("{prefix}{arity}"))
        }) || self
            .function_mapping
            .keys()
            .any(|key| key.starts_with(&prefix))
    }

    /// Whether the running code is inside the call of the top-level function
    /// it was written in (or at the top of a namespace): the frames it was
    /// written in are all live, down to that call's. A closure that has
    /// left its call, or runs on another VM, is not.
    fn written_in_live_call(&self) -> bool {
        let mut idx = self.scope_stack.len();
        while idx > 0 {
            idx -= 1;
            let scope = &self.scope_stack[idx];
            if scope.is_boundary {
                return true;
            }
            if let Some(link) = scope.link {
                match self.live_link_target(link) {
                    Some(target) if target < idx => idx = target + 1,
                    _ => return false,
                }
            }
        }
        true
    }

    /// The nearest record of a call's declarations among the scopes below
    /// `start`, found the way a name is: through frames and their links.
    fn family_in_reach(&self, start: usize) -> Option<Arc<crate::lang::bytecode::Family>> {
        let mut idx = start.min(self.scope_stack.len());
        while idx > 0 {
            idx -= 1;
            let scope = &self.scope_stack[idx];
            if let Some(family) = &scope.family {
                return Some(Arc::clone(family));
            }
            if scope.is_boundary {
                return None;
            }
            if let Some(link) = scope.link {
                match self.live_link_target(link) {
                    Some(target) if target < idx => idx = target + 1,
                    _ => return None,
                }
            }
        }
        None
    }

    /// What the records in reach of the running code know of the
    /// declaration `name`, and the record that knows it. What any of them
    /// knows of the declaration itself comes before a stand-in for it.
    fn family_member(
        &self,
        name: &str,
    ) -> Option<(
        crate::lang::bytecode::FamilyMember,
        Arc<crate::lang::bytecode::Family>,
    )> {
        self.family_member_from(self.scope_stack.len(), name)
    }

    /// [`Self::family_member`] for code whose scopes are those below `start`.
    fn family_member_from(
        &self,
        start: usize,
        name: &str,
    ) -> Option<(
        crate::lang::bytecode::FamilyMember,
        Arc<crate::lang::bytecode::Family>,
    )> {
        let mut stand_in = None;
        let mut idx = start.min(self.scope_stack.len());
        while idx > 0 {
            idx -= 1;
            let scope = &self.scope_stack[idx];
            if let Some(family) = &scope.family {
                match family.find(name) {
                    Some(known @ (crate::lang::bytecode::FamilyMember::StandIn(_), _)) => {
                        stand_in.get_or_insert(known);
                    }
                    Some(known) => return Some(known),
                    None => {}
                }
            }
            if scope.is_boundary {
                break;
            }
            if let Some(link) = scope.link {
                match self.live_link_target(link) {
                    Some(target) if target < idx => idx = target + 1,
                    _ => break,
                }
            }
        }
        stand_in
    }

    /// `value`, a member of `family`, as code reads it: a closure holds the
    /// record it came from, so what it reaches next is found there too.
    fn in_family(value: Val, family: &Arc<crate::lang::bytecode::Family>) -> Val {
        if let Val::Box(boxed) = &value
            && let Some(lambda) = boxed
                .as_any()
                .downcast_ref::<crate::lang::bytecode::LambdaInfo>()
        {
            let mut lambda = lambda.clone();
            lambda.family = Some(Arc::clone(family));
            return Val::Box(Box::new(lambda));
        }
        value
    }

    /// The record of the running call's declarations, made if the call has
    /// none yet. Its parent is the nearest record in reach of the call: that
    /// of the call its code was written in, which the running closure holds.
    ///
    /// A call gets one when it makes a closure before a declaration the
    /// closure reaches (`join_family`).
    fn call_family(&mut self) -> Option<Arc<crate::lang::bytecode::Family>> {
        let frame = self.scope_stack.iter().rposition(|scope| scope.call)?;
        if self.scope_stack[frame].owns_family {
            return self.scope_stack[frame].family.clone();
        }
        let family = crate::lang::bytecode::Family::new(self.family_in_reach(frame + 1));
        let scope = &mut self.scope_stack[frame];
        scope.family = Some(Arc::clone(&family));
        scope.owns_family = true;
        Some(family)
    }

    /// Give `lambda`, a closure the running call has just made, the call's
    /// record of its declarations, if its code reaches a function or type
    /// the call hasn't declared yet. A closure that lacks nothing gets none.
    pub(crate) fn join_family(&mut self, lambda: &mut crate::lang::bytecode::LambdaInfo) {
        if Self::lacks_local_capture(lambda) {
            lambda.family = self.call_family();
        }
    }

    /// What the record `lambda` holds has for the declaration `name`, once
    /// the call that made the lambda has declared it.
    fn declared_for(lambda: &crate::lang::bytecode::LambdaInfo, name: &str) -> Option<Val> {
        match lambda.family.as_ref()?.find(name)? {
            (crate::lang::bytecode::FamilyMember::Declared(value), family) => {
                Some(Self::in_family(value, &family))
            }
            _ => None,
        }
    }

    /// The call whose record is `family` has declared `name` as `value`:
    /// the record takes it for the closures that hold the record.
    fn declare_in_family(family: &Arc<crate::lang::bytecode::Family>, name: &str, value: &Val) {
        let member = match value {
            Val::Box(boxed) => match boxed
                .as_any()
                .downcast_ref::<crate::lang::bytecode::LambdaInfo>()
            {
                Some(lambda) => {
                    let mut lambda = lambda.clone();
                    // Members reach each other through the record, not
                    // through copies of each other, so the record holds no
                    // member that holds the record. (A closure of this
                    // record that the member captured, in a plain variable
                    // or a collection, is taken care of where the record
                    // stores the member: `Family::declare`.)
                    if lambda.closure_env.keys().any(|held| family.holds(held)) {
                        lambda.closure_env.retain(|held, _| !family.holds(held));
                    }
                    // Its own record is this one, or an empty one below it
                    // (a parallel branch made it): reading it gives it this
                    // one.
                    if lambda.family.as_ref().is_some_and(|own| {
                        own.same(family)
                            || (own.is_empty()
                                && own.parent().is_some_and(|parent| parent.same(family)))
                    }) {
                        lambda.family = None;
                    }
                    Val::Box(Box::new(lambda))
                }
                None => value.clone(),
            },
            _ => value.clone(),
        };
        family.declare(name, member);
    }

    /// The closure constant of the function `qualified` declared in a body,
    /// if it has one that carries its name (it captures something).
    fn local_closure_constant(&self, qualified: &str) -> Option<usize> {
        let mut known = self.local_closures.borrow_mut();
        let constants = &self.program.constants;
        if known.0 > constants.len() {
            *known = (0, AHashMap::new());
        }
        for (index, constant) in constants.iter().enumerate().skip(known.0) {
            if let crate::lang::bytecode::Constant::Val(Val::Box(boxed)) = constant
                && let Some(lambda) = boxed
                    .as_any()
                    .downcast_ref::<crate::lang::bytecode::LambdaInfo>()
                && let Some(name) = &lambda.overloads
            {
                known.1.insert(name.clone(), index);
            }
        }
        known.0 = constants.len();
        known.1.get(qualified).copied()
    }

    /// The scope that holds the captures of a closure over `qualified`, if
    /// the running code is inside a call of it: found the way a name is,
    /// through frames and their links.
    fn closure_scope_in_reach(&self, qualified: &str) -> Option<usize> {
        let mut idx = self.scope_stack.len();
        while idx > 0 {
            idx -= 1;
            let scope = &self.scope_stack[idx];
            if scope.closure_of.as_deref() == Some(qualified) {
                return Some(idx);
            }
            if scope.is_boundary {
                return None;
            }
            if let Some(link) = scope.link {
                match self.live_link_target(link) {
                    Some(target) if target < idx => idx = target + 1,
                    _ => return None,
                }
            }
        }
        None
    }

    /// Immediate `(ns, owner)` of a local declaration `::ns/name@owner`:
    /// `("::ns", "inner@outer")` for `::ns/name@inner@outer`. What follows
    /// the first `@` is the owner's own name, so `::ns/b#2@f` is declared in
    /// `f`, as `::ns/a@f` is.
    fn local_immediate_owner(qualified: &str) -> Option<(&str, &str)> {
        let (ns, local) = qualified.rsplit_once('/')?;
        let (_, owner) = local.split_once('@')?;
        Some((ns, owner.split('.').next().unwrap_or(owner)))
    }

    /// Any closure scope in reach whose function was declared in the same
    /// immediate owner body as `qualified` (for forward sibling calls like
    /// `get-b(y: Str)` returning or calling `b` declared below `get-b`).
    fn owner_closure_scope_in_reach(&self, qualified: &str) -> Option<usize> {
        let target_owner = Self::local_immediate_owner(qualified)?;
        let mut idx = self.scope_stack.len();
        while idx > 0 {
            idx -= 1;
            let scope = &self.scope_stack[idx];
            if let Some(ref other) = scope.closure_of
                && Self::local_immediate_owner(other) == Some(target_owner)
            {
                return Some(idx);
            }
            if scope.is_boundary {
                return None;
            }
            if let Some(link) = scope.link {
                match self.live_link_target(link) {
                    Some(target) if target < idx => idx = target + 1,
                    _ => return None,
                }
            }
        }
        None
    }

    /// The closure of the function `name` declared in a body, when the
    /// running code is inside a call of it.
    pub(crate) fn running_closure(&self, name: &str) -> Option<Val> {
        if !crate::lang::compiler::local_names::is_local_name(name) {
            return None;
        }
        let qualified = format!("{}/{}", self.current_namespace, name);
        self.closure_scope_in_reach(&qualified)?;
        self.stand_in_closure(&qualified)
    }

    /// Whether `qualified` (`::ns/b@owner`) is stored directly by `owner`'s
    /// `FunctionInfo` (rather than inside an inner lambda). Worked out once
    /// per name for the functions the program has.
    fn owner_function_stores_local(&self, qualified: &str) -> bool {
        let functions = self.program.functions.len();
        let mut known = self.stored_locals.borrow_mut();
        if known.0 != functions {
            *known = (functions, AHashMap::new());
        }
        if let Some(&stored) = known.1.get(qualified) {
            return stored;
        }
        let stored = self.scan_owner_function_for_local(qualified);
        known.1.insert(qualified.to_string(), stored);
        stored
    }

    fn scan_owner_function_for_local(&self, qualified: &str) -> bool {
        let Some((ns, owner)) = Self::local_immediate_owner(qualified) else {
            return false;
        };
        let local = &qualified[ns.len() + 1..];
        let is_owner = |f: &crate::lang::bytecode::FunctionInfo| {
            (f.namespace == ns && f.name == owner)
                || f.name
                    .strip_prefix(ns)
                    .and_then(|rest| rest.strip_prefix('/'))
                    == Some(owner)
        };
        self.program
            .functions
            .iter()
            .filter(|f| is_owner(f))
            .any(|f| {
                f.instructions.iter().any(|inst| match inst {
                    Instruction::StoreVar { var_name, .. } => self
                        .get_constant_string(*var_name)
                        .is_ok_and(|s| &*s == local),
                    _ => false,
                })
            })
    }

    /// Scope index (`len`-style exclusive upper bound) for `stand_in_closure`
    /// when `qualified` has no closure scope in reach: steps out of inner
    /// `Lambda` call frames when `qualified` belongs to the enclosing function.
    fn stand_in_lookup_start(&self, qualified: &str) -> usize {
        let mut start = self.scope_stack.len();
        if !self.owner_function_stores_local(qualified) {
            return start;
        }
        while start > 0 {
            let Some(call_idx) = self.scope_stack[..start].iter().rposition(|s| s.call) else {
                break;
            };
            let call_scope = &self.scope_stack[call_idx];
            if call_scope.is_boundary || call_scope.closure_of.is_some() {
                break;
            }
            let Some(link) = call_scope.link else {
                break;
            };
            let Some(target) = self.live_link_target(link) else {
                break;
            };
            if target >= call_idx || self.scope_stack[target].closure_of.is_some() {
                break;
            }
            start = target + 1;
        }
        start
    }

    /// A closure over the function `qualified` declared in a body, made
    /// where the function has no value in reach (see `load_variable`).
    /// Inside a call of the function it holds what that call's closure
    /// holds. Inside a call of a function declared beside it, it reads the
    /// body's variables as they are (see `closure_from_scope`). Elsewhere
    /// it captures by name from the running code. It holds the record of
    /// declarations in reach, as the closure of the declaration would.
    fn stand_in_closure(&self, qualified: &str) -> Option<Val> {
        if let Some(own) = self.closure_scope_in_reach(qualified) {
            return self.closure_from_scope(qualified, own);
        }
        if let Some(sibling) = self.owner_closure_scope_in_reach(qualified) {
            return self.closure_from_scope(qualified, sibling);
        }
        let mut closure = self.local_closure(qualified)?;
        let captures = closure.code();
        let start = self.stand_in_lookup_start(qualified);
        for name in &captures.capture_vars {
            if let Some(value) = self.lookup_from(start, name) {
                closure.closure_env.insert(name.clone(), value);
            }
        }
        closure.defining_frame = start.checked_sub(1).map(|innermost| {
            let boundary = self.scope_stack[..start]
                .iter()
                .enumerate()
                .rev()
                .find(|(_, scope)| scope.is_boundary)
                .map(|(index, scope)| (index, scope.frame_id));
            crate::lang::bytecode::FrameLink {
                scope: (innermost, self.scope_stack[innermost].frame_id),
                boundary,
            }
        });
        closure.family = self.family_in_reach(self.scope_stack.len());
        Some(Val::Box(Box::new(closure)))
    }

    /// What stands in for the function `name` on another VM, for `waiting`,
    /// a closure of a live call that reaches the function before the call
    /// has declared it: a closure over the function that reads the call's
    /// variables as they are now, which is what a call of `waiting` here
    /// would run (see `closure_from_scope`), and takes the rest from what
    /// `waiting` holds.
    fn stand_in_over_definer(
        &self,
        waiting: &crate::lang::bytecode::LambdaInfo,
        name: &str,
    ) -> Option<Val> {
        let link = waiting.defining_frame?;
        let definer = self.live_link_target(link)?;
        let qualified = format!("{}/{}", waiting.defining_namespace, name);
        let Some(mut closure) = self.local_closure(&qualified) else {
            // A function that captures nothing is the same wherever it runs.
            return self
                .is_registered_function(&qualified)
                .then(|| crate::lang::runtime::function_ref::function_ref(qualified));
        };
        for capture in &closure.code().capture_vars {
            if let Some(value) = self
                .lookup_in_definer_call(definer, capture)
                .or_else(|| waiting.closure_env.get(capture).cloned())
            {
                closure.closure_env.insert(capture.clone(), value);
            }
        }
        closure.defining_frame = Some(link);
        closure.family = waiting.family.clone();
        Some(Val::Box(Box::new(closure)))
    }

    /// The closure constant of the function `qualified` declared in a body,
    /// with nothing captured yet.
    fn local_closure(&self, qualified: &str) -> Option<crate::lang::bytecode::LambdaInfo> {
        let constant = self.local_closure_constant(qualified)?;
        let crate::lang::bytecode::Constant::Val(Val::Box(boxed)) =
            self.program.constants.get(constant)?
        else {
            return None;
        };
        let mut closure = boxed
            .as_any()
            .downcast_ref::<crate::lang::bytecode::LambdaInfo>()?
            .clone();
        closure.closure_env.clear();
        Some(closure)
    }

    /// A closure over `qualified` made from the closure scope at `index`.
    ///
    /// When the scope is the function's own, the closure holds what the
    /// scope holds of its captures, and reads the rest where the scope's
    /// closure was made while that call is live. When it is the scope of a
    /// function declared beside it, the function's own declaration hasn't
    /// run: the closure reads the body's variables as they are now, which
    /// is what the declaration will capture, and takes from the sibling's
    /// captures only what the body no longer has (it has returned). Either
    /// way it holds the record of declarations the scope's closure holds.
    fn closure_from_scope(&self, qualified: &str, index: usize) -> Option<Val> {
        let mut closure = self.local_closure(qualified)?;
        let captures = closure.code();
        let scope = &self.scope_stack[index];
        let scope_link = scope.link;
        let live_definer = scope_link.and_then(|link| self.live_link_target(link));
        let own = scope.closure_of.as_deref() == Some(qualified);
        for name in &captures.capture_vars {
            let held = || match scope.held(name)? {
                Ok(value) => Some(value.clone()),
                Err(()) => {
                    self.note_moved_read(name);
                    None
                }
            };
            let current =
                || live_definer.and_then(|target| self.lookup_in_definer_call(target, name));
            let value = if own {
                held().or_else(current)
            } else {
                current().or_else(held)
            };
            if let Some(value) = value {
                closure.closure_env.insert(name.clone(), value);
            }
        }
        closure.defining_frame = scope_link;
        closure.family = scope.family.clone().or_else(|| self.family_in_reach(index));
        Some(Val::Box(Box::new(closure)))
    }

    /// A binding visible from the current frame: what a lambda created here
    /// would capture.
    fn lookup_in_current_call(&self, name: &str) -> Option<Val> {
        self.lookup_from(self.scope_stack.len(), name)
    }

    /// A binding in the scopes below `start`, innermost first. The walk
    /// stops at the frame of a top-level function call, and at a lambda
    /// call's frame it continues in the frames the lambda was created in,
    /// while they are live, rather than in its caller's.
    fn lookup_from(&self, start: usize, name: &str) -> Option<Val> {
        let mut idx = start.min(self.scope_stack.len());
        let mut left_function = false;
        while idx > 0 {
            idx -= 1;
            let scope = &self.scope_stack[idx];
            match scope.held(name) {
                Some(Ok(value)) => return Some(value.clone()),
                Some(Err(())) => {
                    self.note_moved_read(name);
                    return None;
                }
                None => {}
            }
            if scope.is_boundary {
                return None;
            }
            if let Some(link) = scope.link {
                match self.live_link_target(link) {
                    // Continue at the target: the loop steps down to it.
                    Some(target) if target < idx => idx = target + 1,
                    _ => return None,
                }
            } else if !left_function && let Some(function) = scope.function {
                left_function = true;
                if let Some(value) = self.declared_capture(idx, function, name) {
                    return Some(value);
                }
            }
        }
        None
    }

    /// What `function`, declared in a body, captured of `name` at its
    /// declaration, for a call of it by name whose frame is at `frame`.
    ///
    /// Such a call runs without the scope of the function's closure when
    /// the function reads no variable of the body (the compiler's
    /// `calls_closure`). A name the body binds after the declaration is not
    /// one the function reads: it means what it meant at the declaration,
    /// which the closure the declaration bound holds, as a call through
    /// that closure and a lambda in its place read it. A name with no
    /// meaning then is read by name where the call runs.
    fn declared_capture(&self, frame: usize, function: FunctionId, name: &str) -> Option<Val> {
        let qualified = self.program.functions.get(function as usize)?.name.as_str();
        let own = qualified.rsplit_once('/').map_or(qualified, |(_, own)| own);
        if own == name {
            return None;
        }
        let mut idx = frame;
        while idx > 0 {
            idx -= 1;
            let scope = &self.scope_stack[idx];
            if let Some(declared) = scope.binding(own) {
                let Val::Box(boxed) = declared else {
                    return None;
                };
                return boxed
                    .as_any()
                    .downcast_ref::<crate::lang::bytecode::LambdaInfo>()?
                    .closure_env
                    .get(name)
                    .cloned();
            }
            if scope.is_boundary {
                return None;
            }
            if let Some(link) = scope.link {
                match self.live_link_target(link) {
                    Some(target) if target < idx => idx = target + 1,
                    _ => return None,
                }
            }
        }
        None
    }

    /// Record a read of a binding whose value was taken (see
    /// [`MovedBinding`]). The lookup that found it reports the name unbound;
    /// the read and the calls around it then fail (`check_moved_read`).
    fn note_moved_read(&self, name: &str) {
        debug_assert!(
            false,
            "variable '{name}' was read after a LoadVar took its value"
        );
        if self.moved_read.borrow().is_none() {
            *self.moved_read.borrow_mut() = Some(name.to_string());
        }
    }

    /// Fail if a lookup read a moved binding. It stays failed until the
    /// VM is reset: a caller that tolerates a failed lookup (a capture
    /// that falls back to the namespace, a contained call) must not turn
    /// the read into a wrong value further on.
    fn check_moved_read(&self) -> VmResult<()> {
        match self.moved_read.borrow().as_deref() {
            None => Ok(()),
            Some(name) => Err(VmError::runtime(format!(
                "internal error: variable '{name}' was read after its value was moved"
            ))),
        }
    }

    /// Take the part at `key` out of the variable that the `LoadVar` just
    /// before loaded into register `object`: the plan marked the two as the
    /// last read of that part (`moves::flag::FIELD`). `None`, with nothing
    /// taken, as [`take_field_of`] says.
    fn take_field(&mut self, object: RegisterId, key: &Val) -> Option<Val> {
        let (scope, position) = self.field_source.take()?;
        let slot = self
            .registers
            .get_mut(self.register_base + object as usize)?;
        let scope = self.scope_stack.get_mut(scope)?;
        let (_, binding) = scope.variables_mut().get_index_mut(position)?;
        // The register holds the object too, and is read by nothing else.
        *slot = Val::Null;
        match take_field_of(binding, key) {
            Some((part, moved)) => {
                scope.holed |= u64::from(moved) << position;
                Some(part)
            }
            None => {
                *slot = binding.clone();
                None
            }
        }
    }

    /// Read `name` as the plan (`lang::moves`) marked this load of it, one of
    /// a binding of the current call's frame: for the last time, or for the
    /// last time before it is stored again, or (`moves::flag::FIELD`) to use
    /// nothing of it that was or will be taken out.
    /// A Vec or Map bound in one of this call's own scopes that is read for
    /// the last time is moved out, so the register it goes to is its only
    /// holder; anything else is read as `lookup_variable` reads it.
    fn take_variable(&mut self, name: &str, moves: u8) -> VmResult<Val> {
        // Meta holds calls unevaluated, and one runs when its value is
        // passed to a function, looking its names up in the frame of
        // whoever passes it. Once a program has read meta, bindings stay.
        let stays = self.meta_calls_read.load(Ordering::Relaxed);
        let last = moves & (flag::VAR | flag::REBOUND) != 0;
        let field = moves & flag::FIELD != 0;
        self.field_source = None;
        for (index, scope) in self.scope_stack.iter_mut().enumerate().skip(1).rev() {
            let holed = scope.holed;
            if let Some((position, _, value)) = scope.variables_mut().get_full_mut(name) {
                // What was moved goes to the lookup, which reports it.
                if is_moved_binding(value) || !field && is_holed(holed, position) {
                    break;
                }
                if last && !stays && is_takeable(value) {
                    return Ok(std::mem::replace(value, Val::Box(Box::new(MovedBinding))));
                }
                // What stays is read here: this is the binding a lookup
                // finds first.
                if field && !stays && position < 64 {
                    self.field_source = Some((index, position));
                }
                return Ok(value.clone());
            }
            // The frame of the current call: what is below it is
            // another call's, or the lambda's definer's.
            if scope.call {
                break;
            }
        }
        self.lookup_variable(name)
    }

    /// The live scope a lambda's frame link points at: where it was created,
    /// or failing that its defining top-level call's frame.
    fn live_link_target(&self, link: crate::lang::bytecode::FrameLink) -> Option<usize> {
        let live = |(index, frame_id): (usize, u64)| {
            self.scope_stack
                .get(index)
                .is_some_and(|scope| scope.frame_id == frame_id)
                .then_some(index)
        };
        live(link.scope).or_else(|| link.boundary.and_then(live))
    }

    /// A binding visible where `lambda` was created, while that call is
    /// live. A native given a lazy argument uses it to see the caller's
    /// locals, as the argument's own code would.
    pub(crate) fn lookup_in_lambda_definer(
        &self,
        lambda: &crate::lang::bytecode::LambdaInfo,
        name: &str,
    ) -> Option<Val> {
        let target = self.live_link_target(lambda.defining_frame?)?;
        self.lookup_from(target + 1, name)
    }

    /// A binding in the call that created a lambda, whose innermost scope
    /// then was `definer`: the scopes that call has opened since (a parallel
    /// flow's, holding its branches' results), then `definer` and what it
    /// sees. A scope above another call's frame belongs to that call.
    fn lookup_in_definer_call(&self, definer: usize, name: &str) -> Option<Val> {
        let opened_since = self.scope_stack.get(definer + 1..).unwrap_or_default();
        let opened_since = &opened_since[..opened_since
            .iter()
            .position(|scope| scope.call)
            .unwrap_or(opened_since.len())];
        match opened_since.iter().rev().find_map(|scope| scope.held(name)) {
            Some(Err(())) => {
                self.note_moved_read(name);
                None
            }
            Some(Ok(value)) => Some(value.clone()),
            None => self.lookup_from(definer + 1, name),
        }
    }

    /// A name's value in `namespace` or core, where no call's frame is in
    /// scope.
    fn lookup_outside_calls(&self, namespace: &str, name: &str) -> Option<Val> {
        if name.starts_with("::") && name.contains('/') {
            return self.lookup_qualified_variable_immutable(name);
        }
        self.namespace_variables
            .get(namespace)
            .and_then(|vars| vars.get(name).cloned())
            .or_else(|| self.lookup_core_variable(name))
    }

    /// The frames a lambda created now is defined in.
    pub(crate) fn current_frame_link(&self) -> Option<crate::lang::bytecode::FrameLink> {
        let innermost = self.scope_stack.len().checked_sub(1)?;
        let boundary = self
            .scope_stack
            .iter()
            .enumerate()
            .rev()
            .find(|(_, scope)| scope.is_boundary)
            .map(|(index, scope)| (index, scope.frame_id));
        Some(crate::lang::bytecode::FrameLink {
            scope: (innermost, self.scope_stack[innermost].frame_id),
            boundary,
        })
    }

    /// `value` readied for a VM that has none of this one's frames (a
    /// parallel branch, `pmap`), if it is a lambda: every capture it
    /// couldn't resolve at creation is filled from the frames of the call
    /// that made it (a lambda whose maker has returned reads the running
    /// call's), and the closures it holds take what they left to their
    /// definer's frames.
    ///
    /// A function those closures reach that the call hasn't declared yet has
    /// no value to take. Here a call of such a closure runs a stand-in that
    /// reads the call's variables (`stand_in_closure`); the other VM has no
    /// such variables, so the call's record of declarations gets the
    /// stand-in for it, until the declaration runs.
    pub(crate) fn with_captures_resolved(&self, value: &Val) -> Val {
        let Val::Box(boxed) = value else {
            return value.clone();
        };
        let Some(lambda) = boxed
            .as_any()
            .downcast_ref::<crate::lang::bytecode::LambdaInfo>()
        else {
            return value.clone();
        };
        let mut lambda = lambda.clone();
        let definer = lambda
            .defining_frame
            .and_then(|link| self.live_link_target(link));
        for name in &lambda.code().capture_vars {
            if lambda.closure_env.contains_key(name) {
                continue;
            }
            let found = match definer {
                Some(target) => self.lookup_in_definer_call(target, name),
                None => self.lookup_in_current_call(name),
            };
            if let Some(found) = found {
                lambda.closure_env.insert(name.clone(), found);
            }
        }
        let mut looked_at = Self::HANDED_VALUES;
        if let Some(held) = self.held_closures_resolved(&lambda, 0, &mut looked_at) {
            lambda = held;
        }
        let mut looked_at = Self::HANDED_VALUES;
        self.stand_in_for_undeclared(&lambda, &mut Vec::new(), 0, &mut looked_at);
        Val::Box(Box::new(lambda))
    }

    /// How many of the values held in the Vecs and Maps of code being handed
    /// to another VM are looked at for closures (`with_captures_resolved`):
    /// a hand-over costs no more than this however much the code holds. A
    /// closure held past that many values is handed over as it is.
    const HANDED_VALUES: usize = 4096;

    /// Call `f` with each closure `held` is or, in Vecs and Maps at any
    /// depth, holds, until `looked_at` values have been looked at.
    fn for_each_held_closure<'a>(
        held: &'a Val,
        looked_at: &mut usize,
        f: &mut dyn FnMut(&'a crate::lang::bytecode::LambdaInfo),
    ) {
        if *looked_at == 0 {
            return;
        }
        *looked_at -= 1;
        match held {
            Val::Box(boxed) => {
                if let Some(closure) = boxed
                    .as_any()
                    .downcast_ref::<crate::lang::bytecode::LambdaInfo>()
                {
                    f(closure);
                }
            }
            Val::Vec(items) => {
                for item in items.iter() {
                    if *looked_at == 0 {
                        break;
                    }
                    Self::for_each_held_closure(item, looked_at, f);
                }
            }
            Val::Map(entries) => {
                for item in entries.values() {
                    if *looked_at == 0 {
                        break;
                    }
                    Self::for_each_held_closure(item, looked_at, f);
                }
            }
            _ => {}
        }
    }

    /// Put a stand-in, in the record `lambda` or a closure it captured
    /// holds, for each function its code reaches that the call which made
    /// it, still live, hasn't declared (see `with_captures_resolved`).
    /// `seen` are the functions already stood in for; `looked_at` bounds
    /// the values looked at (`HANDED_VALUES`).
    fn stand_in_for_undeclared(
        &self,
        lambda: &crate::lang::bytecode::LambdaInfo,
        seen: &mut Vec<String>,
        depth: usize,
        looked_at: &mut usize,
    ) {
        if depth > 16 {
            return;
        }
        if let Some(family) = &lambda.family
            && lambda
                .defining_frame
                .is_some_and(|link| self.live_link_target(link).is_some())
        {
            use crate::lang::bytecode::FamilyMember;
            let own = Self::own_local_name(lambda);
            for name in &lambda.code().capture_vars {
                if !crate::lang::compiler::local_names::is_local_name(name)
                    || Some(name.as_str()) == own
                    || lambda.closure_env.contains_key(name)
                    || seen.contains(name)
                    || matches!(family.find(name), Some((FamilyMember::Declared(_), _)))
                {
                    continue;
                }
                let Some(stand_in) = self.stand_in_over_definer(lambda, name) else {
                    continue;
                };
                seen.push(name.clone());
                if let Val::Box(boxed) = &stand_in
                    && let Some(closure) = boxed
                        .as_any()
                        .downcast_ref::<crate::lang::bytecode::LambdaInfo>()
                {
                    self.stand_in_for_undeclared(closure, seen, depth + 1, looked_at);
                }
                family.stand_in(name, stand_in);
            }
        }
        for held in lambda.closure_env.values() {
            let mut closures = Vec::new();
            Self::for_each_held_closure(held, looked_at, &mut |closure| closures.push(closure));
            for closure in closures {
                self.stand_in_for_undeclared(closure, seen, depth + 1, looked_at);
            }
        }
    }

    /// `lambda` with the closures it holds given the variables they read
    /// from their definer's frames when called: those bound after the
    /// closure was made, which a call on another VM can't reach. `None`
    /// when no closure it holds, at any depth, reads one. A closure is held
    /// as a capture, or in a Vec or Map that is one; `looked_at` bounds the
    /// values looked at (`HANDED_VALUES`). A function or type declared
    /// after a closure comes from the record the closure holds
    /// (`bytecode::Family`).
    fn held_closures_resolved(
        &self,
        lambda: &crate::lang::bytecode::LambdaInfo,
        depth: usize,
        looked_at: &mut usize,
    ) -> Option<crate::lang::bytecode::LambdaInfo> {
        if depth > 16 {
            return None;
        }
        let mut changed: Vec<(String, Val)> = Vec::new();
        for (held_name, held) in &lambda.closure_env {
            if let Some(resolved) = self.held_value_resolved(held, depth, looked_at) {
                changed.push((held_name.clone(), resolved));
            }
        }
        if changed.is_empty() {
            return None;
        }
        let mut lambda = lambda.clone();
        lambda.closure_env.extend(changed);
        Some(lambda)
    }

    /// `held`, a value that code being handed to another VM holds, with
    /// the closures in it resolved (`held_closures_resolved`); `None` when
    /// none of them changes.
    fn held_value_resolved(&self, held: &Val, depth: usize, looked_at: &mut usize) -> Option<Val> {
        if *looked_at == 0 {
            return None;
        }
        *looked_at -= 1;
        match held {
            Val::Box(boxed) => {
                let closure = boxed
                    .as_any()
                    .downcast_ref::<crate::lang::bytecode::LambdaInfo>()?;
                let definer = closure
                    .defining_frame
                    .and_then(|link| self.live_link_target(link));
                let mut read: Vec<(String, Val)> = Vec::new();
                if let Some(target) = definer {
                    for name in &closure.code().capture_vars {
                        if !closure.closure_env.contains_key(name)
                            && !crate::lang::compiler::local_names::is_local_name(name)
                            && let Some(value) = self.lookup_in_definer_call(target, name)
                        {
                            read.push((name.clone(), value));
                        }
                    }
                }
                let mut resolved = (!read.is_empty()).then(|| {
                    let mut closure = closure.clone();
                    closure.closure_env.extend(read);
                    closure
                });
                if let Some(inner) = self.held_closures_resolved(
                    resolved.as_ref().unwrap_or(closure),
                    depth + 1,
                    looked_at,
                ) {
                    resolved = Some(inner);
                }
                resolved.map(|resolved| Val::Box(Box::new(resolved)))
            }
            Val::Vec(items) => {
                let mut changed = None;
                for (index, item) in items.iter().enumerate() {
                    if *looked_at == 0 {
                        break;
                    }
                    if let Some(resolved) = self.held_value_resolved(item, depth, looked_at) {
                        Arc::make_mut(changed.get_or_insert_with(|| Arc::clone(items)))[index] =
                            resolved;
                    }
                }
                changed.map(Val::Vec)
            }
            Val::Map(entries) => {
                let mut changed = None;
                for (key, item) in entries.iter() {
                    if *looked_at == 0 {
                        break;
                    }
                    if let Some(resolved) = self.held_value_resolved(item, depth, looked_at) {
                        Arc::make_mut(changed.get_or_insert_with(|| Arc::clone(entries)))
                            .insert(key.clone(), resolved);
                    }
                }
                changed.map(Val::Map)
            }
            _ => None,
        }
    }

    /// The name `lambda` has in its namespace, if it is the closure of a
    /// function declared in a body (`b@f`).
    fn own_local_name(lambda: &crate::lang::bytecode::LambdaInfo) -> Option<&str> {
        let (_, own) = lambda.overloads.as_deref()?.rsplit_once('/')?;
        Some(own)
    }

    /// Whether `lambda` was made without a function or type declared in a
    /// body that its code reaches by name: one declared further down. Its
    /// own name is not one: its calls find the closure they run in.
    fn lacks_local_capture(lambda: &crate::lang::bytecode::LambdaInfo) -> bool {
        if lambda.closure_env.len() >= lambda.capture_vars.len() {
            return false;
        }
        let own = Self::own_local_name(lambda);
        lambda.capture_vars.iter().any(|name| {
            crate::lang::compiler::local_names::is_local_name(name)
                && Some(name.as_str()) != own
                && !lambda.closure_env.contains_key(name)
        })
    }

    /// Get a variable from the VM's namespace registry (similar to lang1's get_var)
    /// This is used to extract variables after execution is complete
    pub fn get_var(&self, namespace_path: Option<&str>, var_name: &str) -> Option<Val> {
        let namespace = match namespace_path {
            Some(ns) => {
                // Ensure namespace path starts with "::" if not already
                if ns.starts_with("::") {
                    ns.to_string()
                } else {
                    format!("::{}", ns)
                }
            }
            None => self.current_namespace.clone(),
        };

        // Look up the variable in the namespace registry
        self.namespace_variables
            .get(&namespace)
            .and_then(|ns_vars| ns_vars.get(var_name))
            .cloned()
    }

    /// Get all variables in a specific namespace
    pub fn get_namespace_vars<'a>(
        &'a self,
        namespace_path: Option<&str>,
    ) -> Option<&'a indexmap::IndexMap<String, Val>> {
        let namespace = match namespace_path {
            Some(ns) => {
                // Ensure namespace path starts with "::" if not already
                if ns.starts_with("::") {
                    ns.to_string()
                } else {
                    format!("::{}", ns)
                }
            }
            None => self.current_namespace.clone(),
        };

        self.namespace_variables.get(&namespace).map(Arc::as_ref)
    }

    /// Get all namespaces and their variables (for debugging/inspection)
    pub fn get_all_namespace_vars(&self) -> &NamespaceVars {
        &self.namespace_variables
    }

    /// Clone all namespaces and their variables into an owned plain map (for REPL state).
    pub fn get_all_namespace_vars_owned(
        &self,
    ) -> indexmap::IndexMap<String, indexmap::IndexMap<String, Val>> {
        self.namespace_variables
            .iter()
            .map(|(ns, vars)| (ns.clone(), (**vars).clone()))
            .collect()
    }

    /// Look up a qualified variable reference (::namespace/var)
    fn lookup_qualified_variable(&mut self, qualified_name: &str) -> VmResult<Val> {
        self.ready_to_look_up(qualified_name);
        // Expect format ::namespace::path/var
        let stripped = qualified_name.trim_start_matches("::");
        if stripped.contains('/')
            && let Some((namespace_path, var_name)) = stripped.rsplit_once('/')
        {
            let full_namespace = format!("::{}", namespace_path);

            // 1) Try runtime namespace variables first (populated during entry execution)
            if let Some(ns_map) = self.namespace_variables.get(&full_namespace)
                && let Some(val) = ns_map.get(var_name)
            {
                return Ok(val.clone());
            }

            // 2) Fall back to Hot AST, if available. A function is looked up
            // below: its definition is no value.
            if let Some(hot_ast) = &self.hot_ast {
                let ns_path = crate::lang::ast::NsPath::from_string(&full_namespace);
                if let Some(namespace) = hot_ast.program.namespaces.get(&ns_path) {
                    for (var, value) in namespace.scope.vars.iter() {
                        if var.sym.name() == var_name
                            && !matches!(value, crate::lang::ast::Value::Fn(_))
                        {
                            let qualified = format!("{}/{}", full_namespace, var_name);
                            if let Some(start) = self
                                .ast_initializers_in_progress
                                .iter()
                                .position(|name| *name == qualified)
                            {
                                let mut cycle = self.ast_initializers_in_progress[start..].to_vec();
                                cycle.push(qualified);
                                return Err(VmError::runtime(format!(
                                    "Value cycle across namespaces: {}",
                                    cycle.join(" -> ")
                                )));
                            }
                            // The initializer names things in its own
                            // namespace, not the reader's, and none of the
                            // reader's variables.
                            let value_clone = value.clone();
                            let reader_namespace =
                                std::mem::replace(&mut self.current_namespace, full_namespace);
                            self.ast_initializers_in_progress.push(qualified);
                            let depth = self.scope_stack.len();
                            self.scope_stack.push(LexicalScope::boundary());
                            let result = self.convert_ast_value_to_runtime_val(&value_clone);
                            self.scope_stack.truncate(depth);
                            self.ast_initializers_in_progress.pop();
                            self.current_namespace = reader_namespace;
                            return result;
                        }
                    }
                    // Variable not found in namespace - don't error yet, try function lookup below
                }
            }

            // 3) Check if this is a core function reference (e.g., ::hot::coll/concat)
            // This allows importing functions as variable aliases: `concat ::hot::coll/concat`
            if let Some(&_function_id) = self.core_functions.get(qualified_name) {
                // Return as a function reference that can be called
                let fn_ref = crate::lang::runtime::function_ref::FunctionRef::new(
                    qualified_name.to_string(),
                );
                return Ok(Val::Box(Box::new(fn_ref)));
            }

            // 4) Also check function_mapping for non-core functions
            if self.function_mapping.contains_key(qualified_name) {
                let fn_ref = crate::lang::runtime::function_ref::FunctionRef::new(
                    qualified_name.to_string(),
                );
                return Ok(Val::Box(Box::new(fn_ref)));
            }

            return Err(VmError::runtime(format!(
                "Namespace variable or function '{}/{}' not found",
                full_namespace, var_name
            )));
        }

        Err(VmError::runtime(format!(
            "Invalid qualified reference format: {}",
            qualified_name
        )))
    }

    /// Check if a value is truthy (used for conditional flows)
    /// Uses the Hot language semantics from val.rs
    fn is_truthy(&self, val: &Val) -> bool {
        val.is_truthy()
    }

    /// Whether the innermost open flow is a parallel flow still collecting
    /// its bindings. Lambdas created in one (its bindings' thunks) capture
    /// at run time, so a binding sees those of earlier dependency levels.
    fn in_parallel_flow(&self) -> bool {
        self.flow_contexts
            .last()
            .is_some_and(|flow| flow.parallel.is_some())
    }

    /// The innermost flow opened by the running function or lambda body. A
    /// binding is collected only by a flow of its own body: a call made
    /// inside a caller's `All<Map>`/`All<Vec>` flow adds nothing to it.
    fn own_flow_context_mut(&mut self) -> Option<&mut FlowContext> {
        if self.flow_contexts.len() > self.flow_frame_base {
            self.flow_contexts.last_mut()
        } else {
            None
        }
    }

    /// Collect flow result from flow context
    fn collect_flow_result(&mut self, flow_context: &FlowContext) -> VmResult<Val> {
        use crate::lang::bytecode::FlowType;

        tracing::trace!(
            "VM: collect_flow_result - flow_type: {:?}, result_modifier: {:?}, branch_results: {:?}",
            flow_context.flow_type,
            flow_context._result_modifier,
            flow_context.cond_branch_results
        );

        match flow_context.flow_type {
            FlowType::Cond | FlowType::CondAll | FlowType::Match | FlowType::MatchAll => {
                // Handle conditional/match flows
                // Apply result modifier
                match flow_context._result_modifier {
                    crate::lang::bytecode::FlowResultModifier::Map => {
                        // Create a map from branch names to results.
                        // Strip the per-cond uniqueness suffix from each branch
                        // name before exposing it as a user-visible map key.
                        let mut result_map = ValIndexMap::default();

                        for (branch_name, branch_result) in &flow_context.cond_branch_results {
                            let key = user_facing_branch_name(branch_name);
                            result_map.insert(Val::from(key.to_string()), branch_result.clone());
                        }

                        tracing::trace!("VM: collect_flow_result |map -> {:?}", result_map);
                        Ok(Val::map(result_map))
                    }
                    crate::lang::bytecode::FlowResultModifier::Vec => {
                        // Create a vector of results (ignore branch names)
                        let result_vec: Vec<Val> = flow_context
                            .cond_branch_results
                            .iter()
                            .map(|(_, result)| result.clone())
                            .collect();

                        tracing::trace!("VM: collect_flow_result |vec -> {:?}", result_vec);
                        Ok(Val::vec(result_vec))
                    }
                    crate::lang::bytecode::FlowResultModifier::One => {
                        // For CondAll/MatchAll, return the last truthy result
                        // For Cond/Match, return the first (and only) truthy result
                        let result = if matches!(
                            flow_context.flow_type,
                            FlowType::CondAll | FlowType::MatchAll
                        ) {
                            flow_context
                                .cond_branch_results
                                .last()
                                .map(|(_, result)| result.clone())
                                .unwrap_or(Val::Null)
                        } else {
                            flow_context
                                .cond_branch_results
                                .first()
                                .map(|(_, result)| result.clone())
                                .unwrap_or(Val::Null)
                        };

                        tracing::trace!("VM: collect_flow_result |one -> {:?}", result);
                        Ok(result)
                    }
                }
            }
            FlowType::Serial | FlowType::Parallel => {
                // For serial/parallel flows, apply result modifiers based on referenced variables
                match flow_context._result_modifier {
                    crate::lang::bytecode::FlowResultModifier::Map => {
                        // Create a map from variable references
                        let mut result_map = ValIndexMap::default();

                        // A function or type declared in the flow by the name
                        // it is written with (`dbl`, not `dbl@f`).
                        for (var_name, var_value) in &flow_context.flow_variable_refs {
                            let key = crate::lang::compiler::local_names::written_name(var_name);
                            result_map.insert(Val::from(key), var_value.clone());
                        }

                        tracing::trace!("VM: Serial/Parallel flow |map -> {:?}", result_map);
                        Ok(Val::map(result_map))
                    }
                    crate::lang::bytecode::FlowResultModifier::Vec => {
                        // Create a vector from variable references (values only)
                        let result_vec: Vec<Val> = flow_context
                            .flow_variable_refs
                            .iter()
                            .map(|(_, value)| value.clone())
                            .collect();

                        tracing::trace!("VM: Serial/Parallel flow |vec -> {:?}", result_vec);
                        Ok(Val::vec(result_vec))
                    }
                    crate::lang::bytecode::FlowResultModifier::One => {
                        // For |one, return the last referenced variable value, or null if none
                        let result = flow_context
                            .flow_variable_refs
                            .last()
                            .map(|(_, value)| value.clone())
                            .unwrap_or(Val::Null);

                        tracing::trace!("VM: Serial/Parallel flow |one -> {:?}", result);
                        Ok(result)
                    }
                }
            }
            FlowType::Pipe => {
                // For pipe flows, apply result modifiers based on pipe step results
                match flow_context._result_modifier {
                    crate::lang::bytecode::FlowResultModifier::Map => {
                        // Create a map from pipe step results
                        let mut result_map = ValIndexMap::default();

                        for (step_name, step_value) in &flow_context.pipe_step_results {
                            result_map.insert(Val::from(step_name.clone()), step_value.clone());
                        }

                        tracing::trace!("VM: Pipe flow |map -> {:?}", result_map);
                        Ok(Val::map(result_map))
                    }
                    crate::lang::bytecode::FlowResultModifier::Vec => {
                        // Create a vector from pipe step results (values only)
                        let result_vec: Vec<Val> = flow_context
                            .pipe_step_results
                            .iter()
                            .map(|(_, value)| value.clone())
                            .collect();

                        tracing::trace!("VM: Pipe flow |vec -> {:?}", result_vec);
                        Ok(Val::vec(result_vec))
                    }
                    crate::lang::bytecode::FlowResultModifier::One => {
                        // For |one, return the last pipe step result, or null if none
                        let result = flow_context
                            .pipe_step_results
                            .last()
                            .map(|(_, value)| value.clone())
                            .unwrap_or(Val::Null);

                        tracing::trace!("VM: Pipe flow |one -> {:?}", result);
                        Ok(result)
                    }
                }
            }
        }
    }

    /// Create a user function value
    pub(crate) fn create_user_function_value(&self, function_name: &str) -> Val {
        // Return a proper boxed FunctionRef so higher-level libs can call it
        crate::lang::runtime::function_ref::function_ref(function_name.to_string())
    }

    /// Extract a human-readable message from a Result.Err payload so the
    /// escalation halt carries the underlying failure (a connect error,
    /// an HTTP status, ...) instead of an opaque placeholder.
    fn result_err_message(err_val: &Val) -> String {
        match err_val {
            Val::Str(s) => (**s).to_owned(),
            // Defensive: a nested Result.Err payload (should no longer be
            // produced) still surfaces its inner message.
            v if v.is_err() => v
                .unwrap_err()
                .map(Self::result_err_message)
                .unwrap_or_else(|| "Error Result encountered".to_string()),
            Val::Map(err_map) => err_map
                .get(&Val::from("msg"))
                .or_else(|| err_map.get(&Val::from("message")))
                .and_then(|v| match v {
                    Val::Str(s) => Some((**s).to_owned()),
                    _ => None,
                })
                .unwrap_or_else(|| err_val.to_string()),
            Val::Null => "Error Result encountered".to_string(),
            other => other.to_string(),
        }
    }

    /// Unwrap result if it's an "ok" result, or fail if it's an error
    /// This implements Hot's automatic Result unwrapping behavior:
    /// - If val is a Result.Ok: return the $val value
    /// - If val is a Result.Err: call fail() with the error $val
    /// - Otherwise: return the value as-is
    ///
    /// Call this only at ordinary Result-consumption boundaries. Callers that
    /// support non-consuming inspection must handle those exceptions first.
    /// Interpolate a template literal's parts, for the interpreter and the
    /// JIT alike: each part's Result is consumed, so an Err halts, and each
    /// value converts with `Str` (which honors type implementations). The
    /// caller gives the parts up: a long text the template starts with is
    /// appended to in place when nothing else holds it.
    pub(crate) fn interpolate_template(&mut self, parts: Vec<Val>) -> VmResult<Val> {
        // Check for template literal recursion
        if self.template_recursion_depth > 15 {
            // An error, not placeholder text: a truncated rendering looks
            // like a successful one.
            return Err(VmError::runtime(format!(
                "Template literals are nested too deeply (more than {} levels). \
                 A `-> Str` conversion that renders its own type recurses once per level.",
                self.template_recursion_depth
            )));
        }
        self.template_recursion_depth += 1;
        let result = self.interpolate_template_parts(parts);
        self.template_recursion_depth -= 1;
        result
    }

    fn interpolate_template_parts(&mut self, mut parts: Vec<Val>) -> VmResult<Val> {
        let mut joined = crate::val::JoinedText::from_parts(&mut parts);
        let result = &mut joined.text;
        let max_template_bytes = crate::lang::runtime::limits::max_string_bytes();
        for part_val in &parts {
            // A Str is itself and an Int its digits, whatever type
            // implementations exist (those are for typed values): they go
            // into the text directly, with no conversion or copy between.
            match part_val {
                Val::Str(s) => {
                    push_template_piece(result, s, max_template_bytes)?;
                    continue;
                }
                Val::Int(i) => {
                    let mut digits = [0u8; 20];
                    let piece = int_digits(*i, &mut digits);
                    push_template_piece(result, piece, max_template_bytes)?;
                    continue;
                }
                _ => {}
            }
            // A Str part is copied as it is; the length check below bounds it.
            if !matches!(part_val, Val::Str(_)) {
                part_val
                    .check_text_shape("template")
                    .map_err(VmError::runtime)?;
            }
            // Automatically unwrap Results in template literals
            let unwrapped_val = self.unwrap_result_if_ok(part_val)?;

            // Convert value to string using Str constructor (supports type implementations).
            // A conversion that fails, or returns an Err, halts as `Str(value)`
            // does outside a template: rendering the error into the text would
            // hand back a successful string.
            let converted = match crate::lang::hot::r#type::str_constructor(self, &[unwrapped_val])
            {
                crate::lang::hot::r#type::HotResult::Ok(value) => {
                    self.unwrap_result_if_ok(&value)?
                }
                crate::lang::hot::r#type::HotResult::Err(error) => {
                    if self.has_failed() || self.has_cancelled() {
                        // The conversion's own halt, reported once: its
                        // text arrives already carrying the prefix.
                        let message = match &error {
                            Val::Str(text) => text.to_string(),
                            other => other.to_string(),
                        };
                        let message = message
                            .strip_prefix("Runtime error: ")
                            .unwrap_or(&message)
                            .to_string();
                        return Err(VmError::runtime(message));
                    }
                    self.unwrap_result_if_ok(&Val::err(error))?
                }
            };
            match converted {
                Val::Str(s) => push_template_piece(result, &s, max_template_bytes)?,
                other => push_template_piece(result, &other.to_string(), max_template_bytes)?,
            }
        }
        Ok(joined.into_val())
    }

    pub(crate) fn unwrap_result_if_ok(&mut self, val: &Val) -> VmResult<Val> {
        // Cache the debug-env check: this runs per argument per call, and
        // std::env::var is far too expensive for that hot path.
        static DBG_UNWRAP: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let dbg_unwrap = *DBG_UNWRAP.get_or_init(|| std::env::var("HOT_DBG_UNWRAP").is_ok());
        if dbg_unwrap && val.is_err() {
            eprintln!("DBG unwrap_result_if_ok on Err");
        }
        // Don't unwrap if this is a lambda - lazy values should not be unwrapped
        if let Val::Box(b) = val
            && b.as_any()
                .downcast_ref::<crate::lang::bytecode::LambdaInfo>()
                .is_some()
        {
            return Ok(val.clone());
        }

        // Check if this is a Result type (variant union format)
        // Format: {$type: "::hot::type/Result.Ok", $val: ...} or {$type: "::hot::type/Result.Err", $val: ...}
        if let Val::Map(m) = val
            && let Some(type_str) = crate::val::tagged_type_name(m)
            && matches!(type_str, "::hot::type/Result.Ok" | "::hot::type/Result.Err")
            && crate::val::is_tagged_wrapper(m)
        {
            // Result.Ok - return the inner value
            if type_str == "::hot::type/Result.Ok" {
                return Ok(m.get(&Val::from("$val")).cloned().unwrap_or(Val::Null));
            }

            // Result.Err - fail with the error
            if type_str == "::hot::type/Result.Err" {
                let err_val = m.get(&Val::from("$val")).cloned().unwrap_or(Val::Null);

                let msg = Self::result_err_message(&err_val);

                // Set VM failure state and return error. The run/task boundary
                // emits terminal status if this halt is not explicitly
                // contained by try-call / if-err.
                self.set_consumed_failure(msg.clone(), err_val.clone());

                return Err(VmError::runtime(format!("Result error: {}", msg)));
            }
        }

        // Not a Result type, return as-is
        Ok(val.clone())
    }

    /// Prepare a call's arguments for its callee. A parameter that is lazy or
    /// declared `Result`, or an argument of a Result-aware native, receives
    /// its argument as it is; every other parameter consumes it: Ok unwraps,
    /// Err halts. Every call path prepares arguments here, so a function
    /// treats its arguments the same however it is called.
    pub(crate) fn prepare_call_args(
        &mut self,
        target: CallTarget<'_>,
        args: Vec<Val>,
    ) -> VmResult<Vec<Val>> {
        // Only a Result needs the callee's parameters; any other value is
        // prepared the same way for every callee.
        let keeps = if args.iter().any(Self::is_result_shaped) {
            self.kept_args(target, &args)
        } else {
            Vec::new()
        };
        args.into_iter()
            .enumerate()
            .map(|(index, arg)| {
                if keeps.get(index).copied().unwrap_or(false) {
                    self.resolve_call_arg(arg)
                } else if arg.is_err() {
                    Err(self.consume_err_arg(target, index, &arg))
                } else {
                    self.prepare_call_arg(arg)
                }
            })
            .collect()
    }

    /// Halt on an Err passed where the callee consumes it. The message
    /// names the parameter and its function, lambda or native, so a halt
    /// far from where the Err was made says why it happened.
    fn consume_err_arg(&mut self, target: CallTarget<'_>, index: usize, arg: &Val) -> VmError {
        let err_val = arg.unwrap_err().cloned().unwrap_or(Val::Null);
        let mut msg = Self::result_err_message(&err_val);
        if let Some(context) = self.consumed_arg_context(target, index) {
            msg = format!("{msg} ({context})");
        }
        self.set_consumed_failure(msg.clone(), err_val);
        VmError::runtime(format!("Result error: {}", msg))
    }

    /// Halt on an Err that compiled code consumes as an argument of a core
    /// function it runs natively (`add`, `is-null`, ...), with the message
    /// the interpreter's call to that function gives.
    pub(crate) fn consume_err_for_core(&mut self, core: &str, index: usize, arg: &Val) -> VmError {
        // The interpreter calls it by name, as the compiled code was.
        let callee = Val::from(core);
        self.consume_err_arg(CallTarget::Value(&callee), index, arg)
    }

    /// `consume_err_for_core` for an argument of a user function.
    pub(crate) fn consume_err_for_function(
        &mut self,
        function_id: FunctionId,
        index: usize,
        arg: &Val,
    ) -> VmError {
        self.consume_err_arg(CallTarget::Function(function_id), index, arg)
    }

    /// Where an argument at `index` of a call to `target` was consumed.
    fn consumed_arg_context(&mut self, target: CallTarget<'_>, index: usize) -> Option<String> {
        const DECLARE: &str = "declare the parameter `Result` to receive Errs";
        let param_name = |names: &[String], variadic: bool| {
            names
                .get(index)
                .or_else(|| names.last().filter(|_| variadic))
                .map(|name| {
                    match name
                        .strip_prefix("__")
                        .and_then(|n| n.parse::<usize>().ok())
                    {
                        // A placeholder lambda's parameters: `%` (`%1`), `%2`, ...
                        Some(0) => "placeholder `%`".to_string(),
                        Some(n) => format!("placeholder `%{}`", n + 1),
                        None => format!("parameter `{name}`"),
                    }
                })
                .unwrap_or_else(|| format!("argument {}", index + 1))
        };
        match target {
            CallTarget::Function(function_id) => {
                let function = self.program.functions.get(function_id as usize)?;
                let param = param_name(&function.param_names, function.is_variadic);
                let name = if function.name.starts_with("::") {
                    function.name.clone()
                } else {
                    format!("{}/{}", function.namespace, function.name)
                };
                let shown = crate::lang::compiler::local_names::strip_local_owner(&name);
                Some(format!("an Err passed to {param} of {shown}; {DECLARE}"))
            }
            CallTarget::Lambda(lambda) if lambda.overloads.is_some() => {
                let name = lambda.overloads.clone().unwrap_or_default();
                let function = crate::lang::runtime::function_ref::function_ref(name);
                self.consumed_arg_context(CallTarget::Value(&function), index)
            }
            CallTarget::Lambda(lambda) => {
                let param = param_name(&lambda.parameters, false);
                Some(format!("an Err passed to {param} of a lambda; {DECLARE}"))
            }
            CallTarget::Native(name) => {
                let shown = crate::lang::compiler::local_names::strip_local_owner(name);
                Some(format!(
                    "an Err passed as argument {} of {shown}, which needs a value; test a Result with is-err or is-ok",
                    index + 1
                ))
            }
            CallTarget::Value(value) => {
                let mut value = value;
                if let Val::Map(map) = value
                    && crate::val::tagged_type_name(map) == Some("::hot::type/Fn")
                    && let Some(inner) = map.get(&Val::from("$val"))
                {
                    value = inner;
                }
                let name = match value {
                    Val::Box(boxed) => {
                        if let Some(lambda) = boxed
                            .as_any()
                            .downcast_ref::<crate::lang::bytecode::LambdaInfo>()
                        {
                            return self.consumed_arg_context(CallTarget::Lambda(lambda), index);
                        }
                        boxed
                            .as_any()
                            .downcast_ref::<crate::lang::runtime::function_ref::FunctionRef>()?
                            .name
                            .clone()
                    }
                    Val::Str(name) => name.to_string(),
                    _ => return None,
                };
                if !name.starts_with("::")
                    && let Ok(Val::Box(boxed)) = self.lookup_variable(&name)
                    && let Some(lambda) = boxed
                        .as_any()
                        .downcast_ref::<crate::lang::bytecode::LambdaInfo>()
                    && !lambda.is_lazy_param
                {
                    return self.consumed_arg_context(CallTarget::Lambda(lambda), index);
                }
                let name = self.resolve_function_name(&name).unwrap_or(name);
                let function_id = self.function_mapping.get(&name).copied().or_else(|| {
                    if !crate::lang::compiler::local_names::is_local_name(&name) {
                        return None;
                    }
                    let prefix = format!("{name}/");
                    self.function_mapping
                        .iter()
                        .find_map(|(key, &id)| key.starts_with(&prefix).then_some(id))
                });
                match function_id {
                    Some(function_id) => {
                        self.consumed_arg_context(CallTarget::Function(function_id), index)
                    }
                    None => self.consumed_arg_context(CallTarget::Native(&name), index),
                }
            }
        }
    }

    /// Keep a halt that a native saw while running Hot code (a callback, a
    /// forced lazy argument) a halt. Unless `fail()`, `cancel()` or a
    /// consumed Err already recorded it, record it here, so the native's
    /// error return escalates at its boundary instead of becoming an Err
    /// value. The message is also the halt's data, which a boundary that
    /// contains the halt (the test runner's) reports.
    pub(crate) fn record_halt(&self, err: &VmError) {
        if !self.has_failed() && !self.has_cancelled() {
            let message = Self::halt_message(err);
            self.set_failure_plain_vm_error(message.clone(), Val::from(message));
        }
    }

    /// What a native returns for a call into the VM: a halt stays one.
    pub(crate) fn halt_result(
        &self,
        result: VmResult<Val>,
    ) -> crate::lang::hot::r#type::HotResult<Val> {
        use crate::lang::hot::r#type::HotResult;
        match result {
            Ok(value) => HotResult::Ok(value),
            Err(error) => {
                self.record_halt(&error);
                HotResult::Err(Val::from(error.to_string()))
            }
        }
    }

    /// A halt's message without the error kind's prefix.
    pub(crate) fn halt_message(err: &VmError) -> String {
        match err {
            VmError::RuntimeError(error) if error.location.is_none() => error.message.clone(),
            other => other.to_string(),
        }
    }

    /// The value of a lazy argument: its thunk is evaluated as if its
    /// expression were written here (an Err value comes back as a value; a
    /// halt inside it propagates). Any other value, a function value
    /// included, is returned as it is.
    pub(crate) fn force_lazy(&mut self, value: &Val) -> VmResult<Val> {
        if let Val::Box(boxed) = value
            && let Some(lambda) = boxed
                .as_any()
                .downcast_ref::<crate::lang::bytecode::LambdaInfo>()
            && lambda.is_lazy_param
            && lambda.parameters.is_empty()
        {
            return self.execute_lambda(value, &[]);
        }
        Ok(value.clone())
    }

    /// The subject of a `match` with no arm that names `Result`: what an Ok
    /// holds, or any other value as it is. An Err halts, as one passed to a
    /// parameter does.
    pub(crate) fn consume_match_subject(&mut self, value: Val) -> VmResult<Val> {
        let value = match &value {
            Val::Box(_) => self.force_lazy(&value)?,
            _ => value,
        };
        if value.is_err() {
            return Err(self.consume_err_for_match(&value));
        }
        self.unwrap_result_if_ok(&value)
    }

    /// Halt on an Err that a `match` with no `Result` arm consumes.
    pub(crate) fn consume_err_for_match(&mut self, err: &Val) -> VmError {
        let held = err.unwrap_err().cloned().unwrap_or(Val::Null);
        let message = format!(
            "{} (an Err is the subject of a `match` with no arm for it; add a `Result.Err` arm \
             to handle it)",
            Self::result_err_message(&held)
        );
        self.set_consumed_failure(message.clone(), held);
        VmError::runtime(format!("Result error: {message}"))
    }

    /// `prepare_call_args` for a callee held in a register, read only when
    /// an argument is a Result.
    fn prepare_args_for_register(
        &mut self,
        function_register: RegisterId,
        args: Vec<Val>,
    ) -> VmResult<Vec<Val>> {
        if !args.iter().any(Self::is_result_shaped) {
            return args
                .into_iter()
                .map(|arg| self.prepare_call_arg(arg))
                .collect();
        }
        let callee = self.get_register(function_register)?.clone();
        self.prepare_call_args(CallTarget::Value(&callee), args)
    }

    /// The arguments of a spread call (`f(a, ...rest)`) to the value
    /// `function`, prepared for it: `spread` says which of `given` are
    /// spread. A spread operand must be a Vec; its items and the other
    /// arguments reach the callee as the arguments of any call do.
    pub(crate) fn spread_call_args(
        &mut self,
        function: &Val,
        given: Vec<Val>,
        spread: impl Fn(usize) -> bool,
    ) -> VmResult<Vec<Val>> {
        let mut args = Vec::with_capacity(given.len());
        for (index, arg) in given.into_iter().enumerate() {
            if !spread(index) {
                args.push(arg);
                continue;
            }
            // The spread operand is consumed: it must be a Vec.
            let unwrapped = self.unwrap_result_if_ok(&arg)?;
            match self.resolve_call_arg(unwrapped)? {
                Val::Vec(items) => args.extend(items.iter().cloned()),
                other => {
                    return Err(VmError::runtime(format!(
                        "Cannot spread non-vector value: {:?}",
                        other
                    )));
                }
            }
        }
        if !args.iter().any(Self::is_result_shaped) {
            return args
                .into_iter()
                .map(|arg| self.prepare_call_arg(arg))
                .collect();
        }
        self.prepare_call_args(CallTarget::Value(function), args)
    }

    /// Which arguments of a call to `target` pass as they are.
    fn kept_args(&mut self, target: CallTarget<'_>, args: &[Val]) -> Vec<bool> {
        match target {
            CallTarget::Function(function_id) => (0..args.len())
                .map(|index| self.program.keeps_param(function_id, index))
                .collect(),
            CallTarget::Lambda(lambda) => match &lambda.overloads {
                Some(name) => {
                    let function = crate::lang::runtime::function_ref::function_ref(name.clone());
                    self.kept_args(CallTarget::Value(&function), args)
                }
                None => (0..args.len())
                    .map(|index| lambda.keeps_param(index))
                    .collect(),
            },
            CallTarget::Native(name) => vec![Self::is_result_aware_native(name); args.len()],
            CallTarget::Value(value) => {
                let mut value = value;
                if let Val::Map(map) = value
                    && crate::val::tagged_type_name(map) == Some("::hot::type/Fn")
                    && let Some(inner) = map.get(&Val::from("$val"))
                {
                    value = inner;
                }
                let name = match value {
                    Val::Box(boxed) => {
                        if let Some(lambda) = boxed
                            .as_any()
                            .downcast_ref::<crate::lang::bytecode::LambdaInfo>()
                        {
                            return self.kept_args(CallTarget::Lambda(lambda), args);
                        }
                        match boxed
                            .as_any()
                            .downcast_ref::<crate::lang::runtime::function_ref::FunctionRef>()
                        {
                            Some(function_ref) => function_ref.name.clone(),
                            None => return Vec::new(),
                        }
                    }
                    Val::Str(name) => name.to_string(),
                    _ => return Vec::new(),
                };
                // `call-lib` and `call` hand their arguments on themselves.
                if name == "call-lib" || name == "call" {
                    return Vec::new();
                }
                // A bare name dispatches to a lambda bound in scope before
                // any function of that name (`unified_function_lookup`), so
                // that lambda's parameters decide: `f (x: Result) {...}`
                // bound at top level and called as `f(err(...))`.
                if !name.starts_with("::")
                    && let Ok(Val::Box(boxed)) = self.lookup_variable(&name)
                    && let Some(lambda) = boxed
                        .as_any()
                        .downcast_ref::<crate::lang::bytecode::LambdaInfo>()
                    && !lambda.is_lazy_param
                {
                    return self.kept_args(CallTarget::Lambda(lambda), args);
                }
                let name = self.resolve_function_name(&name).unwrap_or(name);
                match self.find_best_function_overload(&name, args) {
                    // The sibling a by-name call dispatches to (see
                    // `execute_user_function_cached`) decides.
                    Some(function_id) => {
                        let function_id = self
                            .overload_for_args(function_id, args)
                            .ok()
                            .flatten()
                            .unwrap_or(function_id);
                        self.kept_args(CallTarget::Function(function_id), args)
                    }
                    None => self.kept_args(CallTarget::Native(&name), args),
                }
            }
        }
    }

    fn prepare_call_arg(&mut self, val: Val) -> VmResult<Val> {
        match val {
            Val::Int(_)
            | Val::Dec(_)
            | Val::Str(_)
            | Val::Bool(_)
            | Val::Byte(_)
            | Val::Bytes(_)
            | Val::Null => Ok(val),
            other => {
                let unwrapped_arg = self.unwrap_result_if_ok(&other)?;
                self.resolve_call_arg(unwrapped_arg)
            }
        }
    }

    /// A call argument, with any call written in meta evaluated. Only a value
    /// read from meta can hold one (see `note_meta_read`), so a program that has
    /// read none skips the walk over the argument, which would cost a read of a
    /// collection time in proportion to its size.
    fn resolve_call_arg(&mut self, arg: Val) -> VmResult<Val> {
        if self.meta_calls_read.load(Ordering::Relaxed) {
            self.resolve_variable_references_in_val(&arg)
        } else {
            Ok(arg)
        }
    }

    /// Note a value `::hot::meta/get` is handing out: meta keeps a call written
    /// in it unevaluated, and it runs when the value is passed to a function.
    pub(crate) fn note_meta_read(&self, value: &Val) {
        if Self::val_needs_resolution(value) {
            self.meta_calls_read.store(true, Ordering::Relaxed);
        }
    }

    /// Helper to decrement function call depth only for non-dispatch functions
    fn decrement_function_call_depth(&mut self, function_name: &str) {
        let is_dispatch_function = function_name == "call-lib" || function_name == "call";
        if !is_dispatch_function {
            self.function_call_depth -= 1;
        }
    }

    /// Resolve a function name to its fully qualified name without executing it
    /// Uses the same resolution logic as unified_function_lookup but returns the resolved name
    pub fn resolve_function_name(&mut self, function_name: &str) -> Option<String> {
        tracing::trace!("VM: Resolving function name '{}'", function_name);
        self.ready_to_look_up(function_name);

        // call-lib is always available
        if function_name == "call-lib" {
            return Some("call-lib".to_string());
        }

        // 1. FULLY QUALIFIED NAMES - Check if they exist
        if function_name.starts_with("::") {
            // Try exact match first
            if self.function_mapping.contains_key(function_name) {
                return Some(function_name.to_string());
            }

            // Try with different arities for overloaded functions
            for arity in 0..=5 {
                let arity_key = format!("{}/{}", function_name, arity);
                if self.function_mapping.contains_key(&arity_key) {
                    return Some(function_name.to_string());
                }
            }

            // Try hotlib lookup for qualified names
            let hotlib_map = crate::lang::hot::get_hotlib_map();
            if hotlib_map.contains_key(function_name) {
                return Some(function_name.to_string());
            }

            return None;
        }

        // 2. CORE FUNCTIONS - Check core function lookup
        if let Some(core_function_name) = self.lookup_core_function_name(function_name) {
            // Verify the core function actually exists
            if self.function_mapping.contains_key(&core_function_name) {
                return Some(core_function_name);
            }

            // Try with different arities
            for arity in 0..=5 {
                let arity_key = format!("{}/{}", core_function_name, arity);
                if self.function_mapping.contains_key(&arity_key) {
                    return Some(core_function_name);
                }
            }

            // Try hotlib lookup
            let hotlib_map = crate::lang::hot::get_hotlib_map();
            if hotlib_map.contains_key(&core_function_name) {
                return Some(core_function_name);
            }
        }

        // 3. CURRENT NAMESPACE - Try namespace qualification
        let qualified_name = format!("{}/{}", self.current_namespace, function_name);

        // Try exact match
        if self.function_mapping.contains_key(&qualified_name) {
            return Some(qualified_name);
        }

        // Try with different arities
        for arity in 0..=5 {
            let arity_key = format!("{}/{}", qualified_name, arity);
            if self.function_mapping.contains_key(&arity_key) {
                return Some(qualified_name);
            }
        }

        // 4. HOTLIB FUNCTIONS - Try unqualified hotlib lookup
        let hotlib_map = crate::lang::hot::get_hotlib_map();
        if hotlib_map.contains_key(function_name) {
            return Some(function_name.to_string());
        }

        None
    }

    /// Compute dispatch cache key from function name and argument type signature.
    ///
    /// Includes the Val discriminant of each argument so that overloads dispatched
    /// by type (e.g. `add(Int, Int)` vs `add(Str, Str)`) get distinct cache entries.
    /// For tagged `Val::Map` values, also includes the nominal type name so
    /// custom types (e.g. `User` vs `Shape`) produce distinct cache keys,
    /// and its `ArgShape` (`Wrap({a: 1})` and `Wrap(42)` share a tag, `1.5`
    /// and `2.0` a type), as `overload_for_args` keys its choice.
    #[inline(always)]
    fn dispatch_cache_key(&self, name: &str, args: &[Val]) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hasher = ahash::AHasher::default();
        name.hash(&mut hasher);
        args.len().hash(&mut hasher);
        for arg in args {
            std::mem::discriminant(arg).hash(&mut hasher);
            if let Val::Map(m) = arg
                && let Some(type_name) = crate::val::tagged_type_name(m)
            {
                type_name.hash(&mut hasher);
                // A plain Map's shape goes with its type name; a tagged
                // value's need not.
                self.dispatch_shape(arg).hash(&mut hasher);
            }
            if let Val::Dec(_) = arg {
                self.dispatch_shape(arg).hash(&mut hasher);
            }
            if let Val::Map(_) | Val::Box(_) = arg {
                // Overload dispatch tells boxed functions, namespaces and
                // iterators apart, and an Ok by its value's type (see
                // `dispatch_type_name`).
                Self::dispatch_type_name(arg).hash(&mut hasher);
            }
        }
        hasher.finish()
    }

    /// Execute a user function and cache the dispatch for future calls.
    /// Name lookups resolve bare and arity-only keys, which ignore argument
    /// types, so the same-arity sibling that best fits the runtime argument
    /// types is called instead (see `overload_for_args`). The cache key
    /// distinguishes argument types at least as finely as that choice.
    #[inline(always)]
    fn execute_user_function_cached(
        &mut self,
        cache_key: u64,
        function_id: FunctionId,
        args: &[Val],
    ) -> VmResult<Val> {
        let chosen = self
            .overload_for_args(function_id, args)?
            .unwrap_or(function_id);
        self.cache_dispatch(cache_key, function_id, chosen);
        self.execute_compiled_user_function(chosen, args)
    }

    /// Remember `chosen` as the overload a call keyed `cache_key` resolves
    /// to, unless the choice among `resolved`'s overloads reads the argument
    /// values (a refinement, a literal union, a collection's contents), which
    /// the key doesn't hold: `pos-or-int(5)` and `pos-or-int(-5)` share it.
    fn cache_dispatch(&mut self, cache_key: u64, resolved: FunctionId, chosen: FunctionId) {
        if self
            .overload_set(resolved)
            .is_none_or(|set| !set.reads_values())
        {
            self.dispatch_cache.insert(cache_key, chosen);
        }
    }

    /// UNIFIED VARIABLE/FUNCTION LOOKUP - Single canonical method for all resolution
    ///
    /// This handles both variables and functions since variables can contain any value,
    /// including functions. Core variables (with core: true metadata) are auto-imported.
    ///
    /// Resolution order:
    /// 1. Fully qualified names (::namespace/var/arity) -> Direct lookup
    /// 2. Unqualified names -> Check in order:
    ///    a) Lexical scope (local variables/functions)
    ///    b) Var alias/ref (follow variable references)
    ///    c) Core variables/functions (auto-imported)
    fn unified_function_lookup(&mut self, function_name: &str, args: &[Val]) -> VmResult<Val> {
        tracing::trace!(
            "VM: Unified lookup for '{}' with {} args",
            function_name,
            args.len()
        );

        // call-lib is the only built-in function and is always available
        if function_name == "call-lib" {
            return self.execute_call_lib_builtin(args);
        }

        // Compute cache key early (cheap hash), but don't check until after lexical scope.
        let cache_key = self.dispatch_cache_key(function_name, args);

        // A qualified name has no binding to shadow it and resolves the same
        // way each time, so the dispatch cache answers it first: no string
        // keys built or probed for a function value called again and again.
        if function_name.starts_with("::")
            && let Some(&cached_fn_id) = self.dispatch_cache.get(&cache_key)
        {
            return self.execute_compiled_user_function(cached_fn_id, args);
        }

        // No special cases - let everything go through unified resolution
        // Vec, Map, etc. are core variables that contain type constructor functions

        // 1. FULLY QUALIFIED NAMES - Direct lookup in function_mapping
        if function_name.starts_with("::") {
            // Try exact match first. The bare name of a type's constructors
            // holds just one of them, so pick the overload the arguments fit,
            // as a direct call does: `PlainDate` called as a function value
            // with a string parses it rather than reading the clock.
            if let Some(&function_id) = self.function_mapping.get(function_name) {
                tracing::trace!(
                    "✅ VM: Found fully qualified function '{}' with ID {}",
                    function_name,
                    function_id
                );
                let fits = self
                    .program
                    .functions
                    .get(function_id as usize)
                    .is_some_and(|info| info.is_variadic || info.arity as usize == args.len());
                let function_id = if fits {
                    function_id
                } else {
                    self.find_best_function_overload(function_name, args)
                        .unwrap_or(function_id)
                };
                return self.execute_user_function_cached(cache_key, function_id, args);
            } else {
                tracing::trace!(
                    "❌ VM: Fully qualified function '{}' not found in function_mapping",
                    function_name
                );
            }

            // Try with arity suffix for overloaded functions
            let arity = args.len();
            let arity_key = format!("{}/{}", function_name, arity);
            if let Some(&function_id) = self.function_mapping.get(&arity_key) {
                tracing::trace!(
                    "✅ VM: Found fully qualified function '{}' with arity {}",
                    function_name,
                    arity
                );
                return self.execute_user_function_cached(cache_key, function_id, args);
            }

            // Try variadic function lookup: check lower arities for variadic functions
            if arity > 1 {
                for try_arity in (1..arity).rev() {
                    let variadic_key = format!("{}/{}", function_name, try_arity);
                    if let Some(&function_id) = self.function_mapping.get(&variadic_key) {
                        // Verify this function is actually variadic
                        if let Some(fn_info) = self.program.functions.get(function_id as usize)
                            && fn_info.is_variadic
                        {
                            tracing::trace!(
                                "✅ VM: Found variadic qualified function '{}' with key '{}' (call arity: {})",
                                function_name,
                                variadic_key,
                                arity
                            );
                            return self.execute_user_function_cached(cache_key, function_id, args);
                        }
                    }
                }
            }

            // Try variadic function lookup: check higher arities for variadic functions called with fewer args
            for try_arity in (arity + 1)..=(arity + 10) {
                let variadic_key = format!("{}/{}", function_name, try_arity);
                if let Some(&function_id) = self.function_mapping.get(&variadic_key) {
                    // Verify this function is actually variadic
                    if let Some(fn_info) = self.program.functions.get(function_id as usize)
                        && fn_info.is_variadic
                    {
                        // Check that the call arity is at least the minimum required
                        let min_arity = fn_info.param_names.len().saturating_sub(1);
                        if arity >= min_arity {
                            tracing::trace!(
                                "✅ VM: Found variadic qualified function '{}' with key '{}' (call arity: {}, func arity: {}, min: {})",
                                function_name,
                                variadic_key,
                                arity,
                                try_arity,
                                min_arity
                            );
                            return self.execute_user_function_cached(cache_key, function_id, args);
                        }
                    }
                }
            }

            // Try hotlib lookup for qualified names
            let hotlib_map = crate::lang::hot::get_hotlib_map();
            if let Some(lib_fn) = hotlib_map.get(function_name) {
                tracing::trace!(
                    "✅ VM: Found fully qualified hotlib function '{}'",
                    function_name
                );
                return match lib_fn {
                    crate::lang::hot::libmap::HotLibFn::LibFn(f) => match f(args) {
                        crate::lang::hot::r#type::HotResult::Ok(val) => Ok(val),
                        crate::lang::hot::r#type::HotResult::Err(err_val) => {
                            self.dispatch_hotlib_err(err_val)
                        }
                    },
                    crate::lang::hot::libmap::HotLibFn::VmAwareFn(f)
                    | crate::lang::hot::libmap::HotLibFn::VmAwareJitFn(f, _) => match f(self, args)
                    {
                        crate::lang::hot::r#type::HotResult::Ok(val) => Ok(val),
                        crate::lang::hot::r#type::HotResult::Err(err_val) => {
                            self.dispatch_hotlib_err(err_val)
                        }
                    },
                };
            }

            // Check for type dispatch with fully qualified names
            if args.len() == 1 {
                // Extract the target type from the fully qualified name (e.g., "::hot::type/Str" -> "Str")
                let target_type = if let Some(last_part) = function_name.split('/').next_back() {
                    last_part
                } else {
                    function_name
                };

                let arg = &args[0];
                let source_type = self.get_value_type_name(arg);

                tracing::trace!(
                    "VM: Checking type dispatch for fully qualified '{}' (target: '{}') with source type '{}'",
                    function_name,
                    target_type,
                    source_type
                );

                if let Some(impl_function_name) =
                    self.resolve_type_implementation(&source_type, target_type)
                {
                    tracing::trace!(
                        "✅ VM: Found type implementation '{}' -> '{}' using function '{}'",
                        source_type,
                        target_type,
                        impl_function_name
                    );

                    // Call the implementation function
                    return self.unified_function_lookup(&impl_function_name, args);
                } else {
                    tracing::trace!(
                        "VM: No type implementation found for '{}' -> '{}'",
                        source_type,
                        target_type
                    );
                }
            }

            // Nothing of that name takes this many arguments, or nothing
            // has that name.
            return Err(VmError::runtime(
                self.no_function_message(function_name, args.len()),
            ));
        }

        // 2. UNQUALIFIED NAMES - Check in specified order

        // 2a. LEXICAL SCOPE - Check if it's a local variable/function
        match self.lookup_variable(function_name) {
            Ok(var_value) => {
                // Skip lazy parameter lambdas - they shouldn't shadow function names
                // If a lazy parameter has the same name as a function (e.g., 'err'),
                // we want to call the function, not the lazy lambda itself
                if let Val::Box(b) = &var_value {
                    if let Some(lambda_info) = b
                        .as_any()
                        .downcast_ref::<crate::lang::bytecode::LambdaInfo>()
                    {
                        if lambda_info.is_lazy_param {
                            tracing::trace!(
                                "VM: Skipping lazy parameter lambda '{}' in lexical scope, will check core functions",
                                function_name
                            );
                            // Continue to core function lookup
                        } else {
                            tracing::trace!(
                                "✅ VM: Found '{}' in lexical scope: {:?}",
                                function_name,
                                var_value
                            );
                            return self.call_function_value(&var_value, args);
                        }
                    } else {
                        tracing::trace!(
                            "✅ VM: Found '{}' in lexical scope: {:?}",
                            function_name,
                            var_value
                        );
                        return self.call_function_value(&var_value, args);
                    }
                } else {
                    tracing::trace!(
                        "✅ VM: Found '{}' in lexical scope: {:?}",
                        function_name,
                        var_value
                    );
                    return self.call_function_value(&var_value, args);
                }
            }
            Err(_) => {
                tracing::trace!("VM: '{}' not found in lexical scope", function_name);
            }
        }

        // 2b. VAR ALIAS/REF - Handled by lexical scope lookup above

        // DISPATCH CACHE: Fast path for previously resolved function calls.
        // Placed AFTER lexical scope check so local shadowing always wins.
        // This avoids repeated format string building and multi-map probing
        // for core functions, namespace-qualified functions, and hotlib lookups.
        if let Some(&cached_fn_id) = self.dispatch_cache.get(&cache_key) {
            tracing::trace!(
                "VM: Dispatch cache hit for '{}' (arity {}) -> fn_id {}",
                function_name,
                args.len(),
                cached_fn_id
            );
            return self.execute_compiled_user_function(cached_fn_id, args);
        }

        // 2c. CORE FUNCTIONS - Check if it's an auto-imported core function
        tracing::trace!("VM: Looking up core function for '{}'", function_name);
        if let Some(core_function_name) = self.lookup_core_function_name(function_name) {
            tracing::trace!(
                "✅ VM: Resolved '{}' to core function '{}'",
                function_name,
                core_function_name
            );

            // Try direct lookup first
            if let Some(&function_id) = self.function_mapping.get(&core_function_name) {
                return self.execute_user_function_cached(cache_key, function_id, args);
            }

            // Try with arity suffix
            let arity_key = format!("{}/{}", core_function_name, args.len());
            if let Some(&function_id) = self.function_mapping.get(&arity_key) {
                return self.execute_user_function_cached(cache_key, function_id, args);
            }

            // Try variadic function lookup (functions with fewer params that accept rest args)
            let arity = args.len();
            for try_arity in (1..arity).rev() {
                let variadic_key = format!("{}/{}", core_function_name, try_arity);
                if let Some(&function_id) = self.function_mapping.get(&variadic_key) {
                    // Verify this function is actually variadic
                    if let Some(fn_info) = self.program.functions.get(function_id as usize)
                        && fn_info.is_variadic
                    {
                        tracing::trace!(
                            "✅ VM: Found variadic core function '{}' with key '{}' (call arity: {})",
                            core_function_name,
                            variadic_key,
                            arity
                        );
                        return self.execute_user_function_cached(cache_key, function_id, args);
                    }
                }
            }

            // Try hotlib lookup
            let hotlib_map = crate::lang::hot::get_hotlib_map();
            if let Some(lib_fn) = hotlib_map.get(&core_function_name) {
                return match lib_fn {
                    crate::lang::hot::libmap::HotLibFn::LibFn(f) => match f(args) {
                        crate::lang::hot::r#type::HotResult::Ok(val) => Ok(val),
                        crate::lang::hot::r#type::HotResult::Err(err_val) => {
                            self.dispatch_hotlib_err(err_val)
                        }
                    },
                    crate::lang::hot::libmap::HotLibFn::VmAwareFn(f)
                    | crate::lang::hot::libmap::HotLibFn::VmAwareJitFn(f, _) => match f(self, args)
                    {
                        crate::lang::hot::r#type::HotResult::Ok(val) => Ok(val),
                        crate::lang::hot::r#type::HotResult::Err(err_val) => {
                            self.dispatch_hotlib_err(err_val)
                        }
                    },
                };
            }
        }

        // 3. FALLBACK - Try current namespace qualification
        let qualified_name = format!("{}/{}", self.current_namespace, function_name);

        // Try exact match
        if let Some(&function_id) = self.function_mapping.get(&qualified_name) {
            tracing::trace!(
                "✅ VM: Found namespace-qualified function '{}' with ID {}",
                qualified_name,
                function_id
            );
            return self.execute_user_function_cached(cache_key, function_id, args);
        }

        // Try with arity suffix
        let arity_key = format!("{}/{}", qualified_name, args.len());
        if let Some(&function_id) = self.function_mapping.get(&arity_key) {
            tracing::trace!(
                "✅ VM: Found namespace-qualified function '{}' with arity {}",
                qualified_name,
                args.len()
            );
            return self.execute_user_function_cached(cache_key, function_id, args);
        }

        // 4. FINAL FALLBACK - Try unqualified hotlib lookup
        let hotlib_map = crate::lang::hot::get_hotlib_map();
        if let Some(lib_fn) = hotlib_map.get(function_name) {
            tracing::trace!(
                "✅ VM: Found unqualified hotlib function '{}'",
                function_name
            );
            return match lib_fn {
                crate::lang::hot::libmap::HotLibFn::LibFn(f) => match f(args) {
                    crate::lang::hot::r#type::HotResult::Ok(val) => Ok(val),
                    crate::lang::hot::r#type::HotResult::Err(err_val) => {
                        self.dispatch_hotlib_err(err_val)
                    }
                },
                crate::lang::hot::libmap::HotLibFn::VmAwareFn(f)
                | crate::lang::hot::libmap::HotLibFn::VmAwareJitFn(f, _) => match f(self, args) {
                    crate::lang::hot::r#type::HotResult::Ok(val) => Ok(val),
                    crate::lang::hot::r#type::HotResult::Err(err_val) => {
                        self.dispatch_hotlib_err(err_val)
                    }
                },
            };
        }

        // 5. TYPE DISPATCH - Check if this is a type conversion call
        if args.len() == 1 {
            // Single argument - check for type implementation
            let arg = &args[0];
            let source_type = self.get_value_type_name(arg);

            tracing::trace!(
                "VM: Checking type dispatch for '{}' with source type '{}'",
                function_name,
                source_type
            );

            if let Some(impl_function_name) =
                self.resolve_type_implementation(&source_type, function_name)
            {
                tracing::trace!(
                    "✅ VM: Found type implementation '{}' -> '{}' using function '{}'",
                    source_type,
                    function_name,
                    impl_function_name
                );

                // Call the implementation function
                return self.unified_function_lookup(&impl_function_name, args);
            } else {
                tracing::trace!(
                    "VM: No type implementation found for '{}' -> '{}'",
                    source_type,
                    function_name
                );
            }
        }

        if let Some(message) = self.arity_mismatch_message(&qualified_name, args.len()) {
            return Err(VmError::runtime_with_ip(message, self.instruction_pointer));
        }

        // Function not found anywhere - add detailed debugging
        tracing::error!(
            "VM: Function '{}' not found anywhere. Current namespace: '{}', IP: {}",
            function_name,
            self.current_namespace,
            self.instruction_pointer
        );

        // Add scope stack information for debugging
        tracing::error!("VM: Scope stack depth: {}", self.scope_stack.len());
        if let Some(current_function) = self.current_debug_function_name() {
            tracing::error!("VM: Current function: {}", current_function);
        }

        Err(VmError::runtime_with_ip(
            format!(
                "Function '{}' not found. Tried: lexical scope, core functions, namespace '{}', hotlib registry, and type dispatch.",
                function_name, self.current_namespace
            ),
            self.instruction_pointer,
        ))
    }

    /// UNIFIED VARIABLE LOOKUP - Single canonical method for all variable resolution
    ///
    /// This is the same as function lookup but returns the variable value directly
    /// instead of trying to call it as a function. Supports core variables with
    /// core: true metadata for auto-import (e.g., PI meta {core: true} 3.14159).
    ///
    /// Resolution order:
    /// 1. Fully qualified names (::namespace/var) -> Direct lookup
    /// 2. Unqualified names -> Check in order:
    ///    a) Lexical scope (local variables)
    ///    b) Var alias/ref (follow variable references)
    ///    c) Core variables (auto-imported variables with core: true)
    pub fn unified_variable_lookup(&mut self, var_name: &str) -> VmResult<Val> {
        // 1) Fully qualified: ::namespace/var
        if var_name.starts_with("::") && var_name.contains('/') {
            return self.lookup_qualified_variable(var_name);
        }

        // 2a) Lexical scope: the current call's frames, then (for a lambda
        // or local function) its definer's, down to the frame of a top-level
        // function call. Never the frames of an unrelated caller.
        if let Some(val) = self.lookup_in_current_call(var_name) {
            // Strings are just strings - no automatic resolution to function references
            return Ok(val);
        }
        self.check_moved_read()?;

        // Current namespace only (no cross-namespace scanning per project rules)
        let ns_val = self
            .namespace_variables
            .get(&self.current_namespace)
            .and_then(|m| m.get(var_name).cloned());
        if let Some(val) = ns_val {
            // Strings are just strings - no automatic resolution
            return Ok(val);
        }

        // 2c) Core variables (auto-imported)
        if let Some(core_val) = self.lookup_core_variable(var_name) {
            return Ok(core_val);
        }

        // Check if we're in a lambda context and this might be a parameter that should have been bound
        let in_lambda_context = self.scope_stack.len() > 1 && self.function_call_depth > 0;

        if in_lambda_context {
            tracing::trace!(
                "VM: Variable '{}' not found in lambda context. Scope stack: {:?}",
                var_name,
                self.scope_stack
                    .iter()
                    .rev()
                    .map(|scope| {
                        let mut scope = scope.clone();
                        format!("Scope: {:?}", scope.variables_mut().keys())
                    })
                    .collect::<Vec<_>>()
            );
        } else {
            tracing::trace!(
                "VM: Variable '{}' not found in unified lookup. Scope stack depth: {}, Current namespace: '{}', Function call depth: {}",
                var_name,
                self.scope_stack.len(),
                self.current_namespace,
                self.function_call_depth
            );
        }

        // A function or type declared in a body by the name it is written
        // with (`g`, not `g#2@f`).
        Err(VmError::runtime(format!(
            "Variable '{}' not found (unified lookup)",
            crate::lang::compiler::local_names::written_name(var_name)
        )))
    }

    // Removed try_resolve_varref_marker - strings are just strings, no automatic resolution

    /// Execute a function call with proper Hot semantics
    fn execute_function_call(&mut self, function_register: u32, args: Vec<Val>) -> VmResult<Val> {
        // A closure is called where it is: a copy of one copies its code and
        // what it captured. Its register gives it up for the call, which
        // runs in registers of its own, and has it back afterwards.
        let index = self.register_base + function_register as usize;
        let holds_closure = matches!(
            self.registers.get(index),
            Some(Val::Box(boxed))
                if boxed.as_any().is::<crate::lang::bytecode::LambdaInfo>()
        );
        if holds_closure {
            let closure = std::mem::replace(&mut self.registers[index], Val::Null);
            let result = self.call_function_val(&closure, args);
            if let Some(register) = self.registers.get_mut(index) {
                *register = closure;
            }
            return result;
        }
        // Inspect without stringifying so lambdas and refs are preserved
        let function_val = self.get_register(function_register as RegisterId)?.clone();
        self.call_register_value(function_val, args)
    }

    /// Call the value a call instruction's function register holds: a
    /// lambda, a function's name, a FunctionRef, or one of those typed.
    pub(crate) fn call_register_value(
        &mut self,
        mut function_val: Val,
        args: Vec<Val>,
    ) -> VmResult<Val> {
        // Unwrap typed Fn maps: `{$type: "::hot::type/Fn", $val: <callable>}`.
        // These appear when a function value is stored in an `Fn`/`Fn?`-typed struct
        // field or constructor slot. The downstream resolver below only knows how to
        // extract a name from `Val::Str` / `Val::Box(FunctionRef)`, so without this
        // unwrap a typed-Fn value reaches the `_ => return Ok(Val::Null)` arm and
        // silently produces a null result. (`call_function_value` performs the same
        // unwrap for the lexical-scope path; this one covers direct-Call dispatch.)
        if let Val::Map(m) = &function_val
            && crate::val::tagged_type_name(m) == Some("::hot::type/Fn")
            && let Some(inner) = m.get(&Val::from("$val"))
        {
            function_val = inner.clone();
        }
        // A var import of a function or type (`Record ::other/Record`) passed
        // as a value is a FunctionAlias: call the function it names.
        if let Val::Map(m) = &function_val
            && crate::val::tagged_type_name(m) == Some("::hot::type/FunctionAlias")
            && let Some(target @ Val::Str(_)) = m.get(&Val::from("$target"))
        {
            function_val = target.clone();
        }
        self.call_function_val_owned(function_val, args)
    }

    /// Call `function_val`, a lambda, a function's name or a FunctionRef,
    /// with arguments the caller gives up, as an interpreted call does:
    /// [`Self::execute_function_call`] once it has read the function, and
    /// compiled code calling a function by its name or through a value.
    pub(crate) fn call_function_val_owned(
        &mut self,
        function_val: Val,
        args: Vec<Val>,
    ) -> VmResult<Val> {
        self.call_function_val(&function_val, args)
    }

    /// [`Self::call_function_val_owned`] for a function the caller keeps.
    fn call_function_val(&mut self, function_val: &Val, mut args: Vec<Val>) -> VmResult<Val> {
        // Determine if this is a dispatch function without stringifying lambdas
        let is_dispatch_function = match function_val {
            Val::Str(name) => &**name == "call-lib" || &**name == "call",
            Val::Box(b) => {
                if let Some(fr) = b
                    .as_any()
                    .downcast_ref::<crate::lang::runtime::function_ref::FunctionRef>()
                {
                    fr.name == "call-lib" || fr.name == "call"
                } else {
                    false
                }
            }
            _ => false,
        };

        if !is_dispatch_function {
            // Cap Hot-level recursion to prevent OS stack overflow from
            // unbounded user recursion. The OS stack is generous (64 MB on
            // worker threads) but a stack overflow bypasses catch_unwind and
            // would crash the host; this check converts deep recursion into a
            // recoverable runtime error instead.
            let max_depth = max_recursion_depth();
            if self.function_call_depth >= max_depth {
                tracing::error!(
                    "Function call recursion limit reached at depth {} (max {})",
                    self.function_call_depth,
                    max_depth,
                );
                return Err(VmError::runtime(recursion_limit_message(
                    self.function_call_depth,
                    max_depth,
                )));
            }
            self.function_call_depth += 1;
        }

        tracing::trace!("VM: Function call - function: {:?}", function_val);

        // Directly execute lambdas without converting to names
        if let Val::Box(b) = function_val
            && b.as_any()
                .downcast_ref::<crate::lang::bytecode::LambdaInfo>()
                .is_some()
        {
            let exec = self.execute_lambda_args(function_val, args.into());
            if !is_dispatch_function {
                self.decrement_function_call_depth("<lambda>");
            }
            return exec;
        }

        // Resolve to a function name for normal dispatch paths.
        // Arc<str> so the common Val::Str case is a refcount bump, not a
        // fresh String allocation on every dispatched call.
        let function_name: Arc<str> = match function_val {
            Val::Str(name) => name.to_arc(),
            Val::Box(boxed_val)
                if let Some(function_ref) = boxed_val
                    .as_any()
                    .downcast_ref::<crate::lang::runtime::function_ref::FunctionRef>(
                ) =>
            {
                Arc::from(function_ref.name.as_str())
            }
            // An enum, called to make a value: by its name, as compiled code
            // calls it.
            Val::Box(boxed_val)
                if let Some(type_ref) = boxed_val
                    .as_any()
                    .downcast_ref::<crate::lang::refs::TypeRef>() =>
            {
                Arc::from(type_ref.name.as_str())
            }
            _ => {
                // Not a function: neither a name nor a dispatch function, so
                // the depth taken above is given back.
                self.decrement_function_call_depth("");
                return Ok(self.not_callable(function_val));
            }
        };
        let function_name: &str = &function_name;
        self.ready_to_look_up(function_name);

        tracing::trace!(
            "VM: Calling function '{}' with {} args",
            function_name,
            args.len()
        );

        // Handle built-in functions first (call-lib only - call is now defined in Hot code)
        if function_name == "call-lib" {
            let result = self.execute_call_lib_builtin(&args);
            if !is_dispatch_function {
                self.decrement_function_call_depth(function_name);
            }
            return result;
        }

        // The direct paths for core functions. Only where the name reaches
        // hot-std's function: a binding in this namespace or a project core
        // function of the same name is called through the lookup, as
        // compiled code calls it.
        if !self
            .native_core_shadows_ref()
            .shadows(&self.current_namespace, function_name)
        {
            match self.core_fast_path_given(function_name, args) {
                Ok(result) => {
                    if !is_dispatch_function {
                        self.decrement_function_call_depth(function_name);
                    }
                    return result;
                }
                Err(unused) => args = unused,
            }
        }

        // Use unified function lookup for all other functions
        let result = self.unified_function_lookup_given(function_name, args);
        if !is_dispatch_function {
            self.decrement_function_call_depth(function_name);
        }
        result
    }

    /// [`Self::core_fast_path`] for a caller that gives its arguments up, as
    /// an interpreted call does: a path that writes a collection writes the
    /// caller's own when nothing else holds it. The arguments come back
    /// untouched when no path takes the call.
    fn core_fast_path_given(
        &mut self,
        function_name: &str,
        args: Vec<Val>,
    ) -> Result<VmResult<Val>, Vec<Val>> {
        if function_name == "concat"
            && matches!(args.as_slice(), [Val::Str(a), Val::Str(b)]
                if crate::lang::hot::coll::concat_str_fits(a, b))
        {
            return Ok(Ok(crate::lang::hot::coll::fast_concat_str_given(args)));
        }
        if function_name == "concat"
            && matches!(args.as_slice(), [Val::Vec(a), Val::Vec(b)]
                if crate::lang::hot::coll::concat_fits(a, b))
        {
            return Ok(Ok(crate::lang::hot::coll::fast_concat_vec_given(args)));
        }
        if function_name == "rest" && matches!(args.as_slice(), [Val::Vec(_)]) {
            return Ok(Ok(crate::lang::hot::coll::fast_rest_vec_given(args)));
        }
        match self.core_fast_path(function_name, &args, true) {
            Some(result) => Ok(result),
            None => Err(args),
        }
    }

    /// [`Self::unified_function_lookup`] for a caller that gives its
    /// arguments up. A bare name that reaches a compiled function or a
    /// lambda binds them by moving: through the value the name is bound to
    /// (a core function's name is bound to its qualified name), or through
    /// the dispatch cache. So does a qualified name that is a compiled
    /// function's. Every other resolution goes through the full lookup,
    /// which this never reorders: a binding of the name is still called
    /// before any function.
    fn unified_function_lookup_given(
        &mut self,
        function_name: &str,
        args: Vec<Val>,
    ) -> VmResult<Val> {
        if function_name != "call-lib" && !function_name.starts_with("::") {
            if let Some(result) = self.call_wrapped_native_by_name(function_name, &args) {
                return result;
            }
            match self.lookup_variable(function_name) {
                Ok(bound) => {
                    // As in the full lookup, a lazy parameter of this name
                    // doesn't shadow the function.
                    let lazy_parameter = matches!(
                        &bound,
                        Val::Box(boxed) if boxed
                            .as_any()
                            .downcast_ref::<crate::lang::bytecode::LambdaInfo>()
                            .is_some_and(|lambda| lambda.is_lazy_param)
                    );
                    if !lazy_parameter {
                        return self.call_function_value_given(&bound, args);
                    }
                }
                Err(_) => {
                    let cache_key = self.dispatch_cache_key(function_name, &args);
                    if let Some(&cached_fn_id) = self.dispatch_cache.get(&cache_key) {
                        return self.execute_compiled_user_function_given(cached_fn_id, args);
                    }
                }
            }
        }
        // A qualified name the dispatch cache knows (see
        // `unified_function_lookup`).
        if function_name.starts_with("::")
            && let Some(&cached_fn_id) = self
                .dispatch_cache
                .get(&self.dispatch_cache_key(function_name, &args))
        {
            return self.execute_compiled_user_function_given(cached_fn_id, args);
        }
        // A qualified name that is a compiled function's: the full lookup's
        // first resolution, with its choice of overload and its cache entry.
        if function_name.starts_with("::")
            && let Some(&function_id) = self.function_mapping.get(function_name)
        {
            let fits = self
                .program
                .functions
                .get(function_id as usize)
                .is_some_and(|info| info.is_variadic || info.arity as usize == args.len());
            let function_id = if fits {
                function_id
            } else {
                self.find_best_function_overload(function_name, &args)
                    .unwrap_or(function_id)
            };
            let chosen = self
                .overload_for_args(function_id, &args)?
                .unwrap_or(function_id);
            let cache_key = self.dispatch_cache_key(function_name, &args);
            self.cache_dispatch(cache_key, function_id, chosen);
            return self.execute_compiled_user_function_given(chosen, args);
        }
        // Its second: the name with this call's argument count, which is
        // how a function with more than one is registered.
        if function_name.starts_with("::")
            && let Some(&function_id) =
                self.function_mapping
                    .get(&format!("{}/{}", function_name, args.len()))
        {
            let chosen = self
                .overload_for_args(function_id, &args)?
                .unwrap_or(function_id);
            let cache_key = self.dispatch_cache_key(function_name, &args);
            self.cache_dispatch(cache_key, function_id, chosen);
            return self.execute_compiled_user_function_given(chosen, args);
        }
        self.unified_function_lookup(function_name, &args)
    }

    /// [`Self::call_function_value`] for a caller that gives its arguments
    /// up: a lambda, or a compiled function the value names, binds them by
    /// moving. Any other value is called as that function calls it.
    fn call_function_value_given(&mut self, function_val: &Val, args: Vec<Val>) -> VmResult<Val> {
        match function_val {
            Val::Str(name) => self.ready_to_look_up(name),
            Val::Box(boxed) => {
                if let Some(function_ref) = boxed
                    .as_any()
                    .downcast_ref::<crate::lang::runtime::function_ref::FunctionRef>(
                ) {
                    self.ready_to_look_up(function_ref.name());
                }
            }
            _ => {}
        }
        // A core function's name is bound to its qualified name, which is
        // called as `execute_function_call_by_qualified_name` calls it.
        if let Val::Str(name) = function_val
            && name.starts_with("::")
            && name.contains('/')
            && let Some(function_id) = self.find_best_function_overload(name, &args)
        {
            let function_id = self
                .overload_for_args(function_id, &args)?
                .unwrap_or(function_id);
            return self.execute_user_function(function_id, args.into());
        }
        if let Val::Box(boxed) = function_val {
            if boxed
                .as_any()
                .downcast_ref::<crate::lang::bytecode::LambdaInfo>()
                .is_some()
            {
                return self.execute_lambda_args(function_val, args.into());
            }
            if let Some(function_ref) = boxed
                .as_any()
                .downcast_ref::<crate::lang::runtime::function_ref::FunctionRef>(
            ) && let Some(function_id) =
                self.find_best_function_overload(function_ref.name(), &args)
            {
                // An arity match ignores the argument types; prefer the
                // overload that fits them, as a direct call does.
                let function_id = self
                    .overload_for_args(function_id, &args)?
                    .unwrap_or(function_id);
                return self.execute_compiled_user_function_given(function_id, args);
            }
        }
        self.call_function_value(function_val, &args)
    }

    /// [`Self::execute_compiled_user_function`] for a caller that gives its
    /// arguments up.
    pub(crate) fn execute_compiled_user_function_given(
        &mut self,
        function_id: u32,
        args: Vec<Val>,
    ) -> VmResult<Val> {
        let args = self.coerce_call_args(function_id, args)?;
        self.execute_user_function(function_id, args.into())
    }

    /// The direct paths for hot-std's core functions, on the argument types
    /// each names: no lookup, no frame. `None` when there is none for this
    /// call, which then goes through hot-std's function.
    ///
    /// The caller has established that `function_name` reaches hot-std's
    /// function, not a binding or a project function of the same name.
    /// `calls` is whether `call` and `apply` are among the paths: compiled
    /// code lowers those itself.
    ///
    /// Tier 1: type-specialized helpers. Tier 2: the library function for
    /// the remaining number combinations. Each library file owns both.
    pub(crate) fn core_fast_path(
        &mut self,
        function_name: &str,
        args: &[Val],
        calls: bool,
    ) -> Option<VmResult<Val>> {
        use crate::lang::hot::r#type::HotResult as HR;
        use crate::lang::hot::{bool, cmp, coll, math};

        macro_rules! fast_return {
            ($val:expr) => {{
                return Some(Ok($val));
            }};
        }
        // A VM built without hot-std (as some tests build one) has
        // only the natives.
        let has_std = !self.core_functions.is_empty();
        // These paths take the argument types they name. Any other
        // (`return None`) goes on to hot-std's function, whose
        // parameter check answers for what it doesn't accept
        // (`ConstraintError.Violation`). So does a native that fails:
        // it only read its arguments, so asking again changes nothing.
        macro_rules! fast_return_hr {
            ($hr:expr) => {
                match $hr {
                    HR::Ok(val) => fast_return!(val),
                    HR::Err(_) if has_std => return None,
                    HR::Err(err_val) => return Some(self.dispatch_hotlib_err(err_val)),
                }
            };
        }
        // For a native that runs user code: its failure is an Err
        // value, as through `call-lib`, and it isn't run again.
        macro_rules! fast_return_once {
            ($hr:expr) => {
                match $hr {
                    HR::Ok(val) => fast_return!(val),
                    HR::Err(err_val) => return Some(self.dispatch_hotlib_err(err_val)),
                }
            };
        }

        if args.len() >= 3
            && let Some(hr) = native_numeric_call(function_name, args)
        {
            fast_return_hr!(hr);
        }

        match args.len() {
            // ── 1-arg fast paths ──────────────────────────────────────
            1 => match function_name {
                "not" => match &args[0] {
                    Val::Bool(b) => fast_return!(bool::fast_not_bool(*b)),
                    _ => fast_return_once!(bool::not(self, args)),
                },
                "is-zero" => match &args[0] {
                    Val::Int(a) => fast_return!(math::fast_is_zero_int(*a)),
                    _ if has_std => return None,
                    _ => fast_return_once!(math::is_zero(args)),
                },
                "is-empty" => match crate::val::as_collection(&args[0]) {
                    Some(Val::Vec(v)) => fast_return!(coll::fast_is_empty_vec(v)),
                    Some(Val::Str(s)) => fast_return!(coll::fast_is_empty_str(s)),
                    Some(Val::Map(m)) => fast_return!(coll::fast_is_empty_map(m)),
                    Some(Val::Null) => fast_return!(Val::Bool(true)),
                    _ if has_std => return None,
                    _ => fast_return_once!(coll::is_empty(args)),
                },
                "length" => match crate::val::as_collection(&args[0]) {
                    Some(Val::Vec(v)) => fast_return!(coll::fast_length_vec(v)),
                    Some(Val::Str(s)) => fast_return!(coll::fast_length_str(s)),
                    Some(Val::Map(m)) => fast_return!(coll::fast_length_map(m)),
                    _ if has_std => return None,
                    _ => fast_return_once!(coll::length(args)),
                },
                "first" => match &args[0] {
                    Val::Vec(v) => fast_return!(coll::fast_first_vec(v)),
                    _ if has_std => return None,
                    _ => fast_return_once!(coll::first(args)),
                },
                "rest" => match &args[0] {
                    Val::Vec(v) => fast_return!(coll::fast_rest_vec(v)),
                    _ if has_std => return None,
                    _ => fast_return_once!(coll::rest(args)),
                },
                "range" => match &args[0] {
                    Val::Int(end) => {
                        // Gate the fast path on the configured collection
                        // size so user code can't allocate a multi-GB Vec
                        // by calling `range(1_000_000_000)`.
                        if let Some(n) =
                            crate::lang::runtime::limits::range_element_count(0, *end, 1)
                            && let Err(e) =
                                crate::lang::runtime::limits::check_collection_size("range", n)
                        {
                            fast_return_hr!(HR::Err(e));
                        }
                        match coll::fast_range_1_int(*end) {
                            Some(val) => fast_return!(val),
                            None => fast_return_hr!(coll::range(args)),
                        }
                    }
                    _ => fast_return_hr!(coll::range(args)),
                },
                _ => {}
            },

            // ── 2-arg fast paths ──────────────────────────────────────
            2 => {
                // Tier 1: Int+Int arithmetic and comparison
                if let (Val::Int(a), Val::Int(b)) = (&args[0], &args[1]) {
                    let result = match function_name {
                        "add" => Some(math::fast_add_int(*a, *b)),
                        "sub" => Some(math::fast_sub_int(*a, *b)),
                        "mul" => Some(math::fast_mul_int(*a, *b)),
                        "mod" => math::fast_mod_int(*a, *b),
                        "div" => math::fast_div_int(*a, *b),
                        "pow" => math::fast_pow_int(*a, *b),
                        "min" => Some(Val::Int(*a.min(b))),
                        "max" => Some(Val::Int(*a.max(b))),
                        "lt" => Some(cmp::fast_lt_int(*a, *b)),
                        "gt" => Some(cmp::fast_gt_int(*a, *b)),
                        "lte" => Some(cmp::fast_lte_int(*a, *b)),
                        "gte" => Some(cmp::fast_gte_int(*a, *b)),
                        "eq" => Some(cmp::fast_eq_int(*a, *b)),
                        "ne" => Some(cmp::fast_ne_int(*a, *b)),
                        _ => None,
                    };
                    if let Some(result) = result {
                        fast_return!(result);
                    }
                }

                // Tier 1: collection operations with common type combos
                match function_name {
                    "get" => match (crate::val::as_collection(&args[0]), &args[1]) {
                        (Some(Val::Vec(v)), Val::Int(i)) => {
                            fast_return!(coll::fast_get_vec_int(v, *i))
                        }
                        (Some(Val::Map(m)), key) => fast_return!(coll::fast_get_map(m, key)),
                        _ if has_std => return None,
                        _ => fast_return_once!(coll::get(args)),
                    },
                    "concat" => match (&args[0], &args[1]) {
                        (Val::Str(a), Val::Str(b)) => match coll::fast_concat_str(a, b) {
                            Some(joined) => fast_return!(joined),
                            None if has_std => return None,
                            None => fast_return_once!(coll::concat(args)),
                        },
                        (Val::Vec(a), Val::Vec(b)) if coll::concat_fits(a, b) => {
                            fast_return!(coll::fast_concat_vec(a, b))
                        }
                        _ if has_std => return None,
                        _ => fast_return_once!(coll::concat_in_vm(self, args)),
                    },
                    "range" => match (&args[0], &args[1]) {
                        (Val::Int(start), Val::Int(end)) => {
                            if let Some(n) =
                                crate::lang::runtime::limits::range_element_count(*start, *end, 1)
                                && let Err(e) =
                                    crate::lang::runtime::limits::check_collection_size("range", n)
                            {
                                fast_return_hr!(HR::Err(e));
                            }
                            match coll::fast_range_2_int(*start, *end) {
                                Some(val) => fast_return!(val),
                                None => fast_return_hr!(coll::range(args)),
                            }
                        }
                        _ => fast_return_hr!(coll::range(args)),
                    },
                    _ => {}
                }

                // Tier 2: math/cmp for non-Int type combos (Dec, mixed, etc.)
                let tier2 = match function_name {
                    "add" => Some(math::add(args)),
                    "sub" => Some(math::sub(args)),
                    "mul" => Some(math::mul(args)),
                    "div" => Some(math::div(args)),
                    "mod" => Some(math::modulo(args)),
                    "pow" => Some(math::pow(args)),
                    // Their overloads check what isn't a number.
                    "min" | "max" => native_numeric_call(function_name, args),
                    "call" | "apply" if calls => self.direct_call(function_name, args),
                    "eq" => Some(cmp::eq(args)),
                    "ne" => Some(cmp::ne(args)),
                    "lt" => Some(cmp::lt(args)),
                    "gt" => Some(cmp::gt(args)),
                    "lte" => Some(cmp::lte(args)),
                    "gte" => Some(cmp::gte(args)),
                    _ => None,
                };
                if let Some(hr) = tier2 {
                    if matches!(function_name, "call" | "apply") {
                        fast_return_once!(hr);
                    }
                    fast_return_hr!(hr);
                }
            }

            // ── 3-arg fast paths ──────────────────────────────────────
            3 => match function_name {
                "range" => match (&args[0], &args[1], &args[2]) {
                    (Val::Int(start), Val::Int(end), Val::Int(step)) => {
                        if let Some(n) =
                            crate::lang::runtime::limits::range_element_count(*start, *end, *step)
                            && let Err(e) =
                                crate::lang::runtime::limits::check_collection_size("range", n)
                        {
                            fast_return_hr!(HR::Err(e));
                        }
                        match coll::fast_range_3_int(*start, *end, *step) {
                            Some(val) => fast_return!(val),
                            None => fast_return_hr!(coll::range(args)),
                        }
                    }
                    _ => fast_return_hr!(coll::range(args)),
                },
                "get" => fast_return_hr!(coll::get(args)),
                _ => {}
            },

            _ => {}
        }
        None
    }

    /// The short name of `function_id` when it is hot-std's core function
    /// and has a direct path (see [`Self::core_fast_path`]).
    fn core_fast_name(&mut self, function_id: FunctionId) -> Option<&'static str> {
        const FAST: [&str; 28] = [
            "not", "is-zero", "is-empty", "length", "first", "rest", "range", "get", "concat",
            "add", "sub", "mul", "div", "mod", "pow", "min", "max", "eq", "ne", "lt", "gt", "lte",
            "gte", "assoc", "merge", "delete", "ok", "err",
        ];
        if let Some(known) = self.core_fast_names.get(&function_id) {
            return *known;
        }
        let name = self
            .program
            .functions
            .get(function_id as usize)
            .map(|function| function.name.as_str());
        let fast = name.and_then(|name| {
            let short = name.strip_prefix("::hot::")?.rsplit('/').next()?;
            let short = FAST.iter().copied().find(|fast| *fast == short)?;
            // A project's core function of the same name is not hot-std's.
            (core_function_name(&self.core_functions, short) == Some(name)).then_some(short)
        });
        self.core_fast_names.insert(function_id, fast);
        fast
    }

    /// A call of `function_id` from compiled code, by a direct path when it
    /// is a core function with one for these arguments. Without this the
    /// call ran hot-std's function, whose body calls the native by name:
    /// several allocations and lookups where the interpreter had none, so
    /// that `get` on a Map was slower compiled than interpreted.
    pub(crate) fn core_call_from_compiled(
        &mut self,
        function_id: FunctionId,
        args: &[Val],
    ) -> Option<VmResult<Val>> {
        let short = self.core_fast_name(function_id)?;
        // A Result argument is unwrapped, or halts, on the way in.
        if args.iter().any(Self::is_result_shaped) {
            return None;
        }
        // Otherwise two calls and a Map built by one write for each key.
        match (short, args) {
            ("ok", [value]) => return Some(Ok(Val::ok(value.clone()))),
            ("err", [value]) => return Some(Ok(Val::err(value.clone()))),
            _ => {}
        }
        self.core_fast_path(short, args, false)
    }

    /// [`Self::core_call_from_compiled`] for hot-std's writers (`assoc`,
    /// `concat`, `merge`, `delete`), with arguments compiled code gives up.
    /// Each of their overloads for these argument types checks its
    /// parameters and calls its native; for plain Maps and Vecs this calls
    /// the native directly, which gets the collection as it is and writes it
    /// in place when nothing else holds it. So does `rest` of a Vec. Other
    /// arguments come back, for hot-std's function.
    pub(crate) fn owned_core_call_from_compiled(
        &mut self,
        function_id: FunctionId,
        args: Vec<Val>,
    ) -> Result<VmResult<Val>, Vec<Val>> {
        let plain_map = |value: &Val| matches!(value, Val::Map(map) if crate::val::tagged_type_name(map).is_none());
        let is_vec = |value: &Val| matches!(value, Val::Vec(_));
        let name = self.core_fast_name(function_id);
        if name == Some("rest") && matches!(args.as_slice(), [Val::Vec(_)]) {
            return Ok(Ok(crate::lang::hot::coll::fast_rest_vec_given(args)));
        }
        let native = match (name, args.as_slice()) {
            (Some("assoc"), [map, _, _]) if plain_map(map) => "::hot::coll/assoc",
            (Some("concat"), [a, b, rest @ ..])
                if is_vec(a) && is_vec(b) && rest.iter().all(is_vec) =>
            {
                "::hot::coll/concat"
            }
            // As in `core_fast_path_given`.
            (Some("concat"), [Val::Str(a), Val::Str(b)])
                if crate::lang::hot::coll::concat_str_fits(a, b) =>
            {
                return Ok(Ok(crate::lang::hot::coll::fast_concat_str_given(args)));
            }
            (Some("merge"), [a, b]) if plain_map(a) && plain_map(b) => "::hot::coll/merge",
            (Some("delete"), [coll, Val::Str(_) | Val::Int(_)]) if plain_map(coll) => {
                "::hot::coll/delete"
            }
            (Some("delete"), [Val::Vec(_), Val::Int(_)]) => "::hot::coll/delete",
            _ => return Err(args),
        };
        if args.iter().any(Self::is_result_shaped) {
            return Err(args);
        }
        Ok(self.execute_call_lib_owned(native, args))
    }

    /// Execute a function call by name (helper for variable function calls)
    pub fn execute_function_call_by_name(
        &mut self,
        function_name: &str,
        args: &[Val],
    ) -> VmResult<Val> {
        tracing::trace!(
            "VM: execute_function_call_by_name called with: '{}'",
            function_name
        );
        self.ready_to_look_up(function_name);

        // Fast paths for common Int operations, where the name reaches
        // hot-std's function (see `execute_function_call`).
        // NOTE: div is excluded because Hot returns Dec when result isn't exact (e.g., div(3,2) = 1.5)
        if args.len() == 2
            && let (Val::Int(a), Val::Int(b)) = (&args[0], &args[1])
            && !self
                .native_core_shadows_ref()
                .shadows(&self.current_namespace, function_name)
        {
            let result = match function_name {
                "add" => Some(crate::lang::hot::math::fast_add_int(*a, *b)),
                "sub" => Some(crate::lang::hot::math::fast_sub_int(*a, *b)),
                "mul" => Some(crate::lang::hot::math::fast_mul_int(*a, *b)),
                "mod" => crate::lang::hot::math::fast_mod_int(*a, *b),
                "lt" => Some(Val::Bool(a < b)),
                "gt" => Some(Val::Bool(a > b)),
                "lte" => Some(Val::Bool(a <= b)),
                "gte" => Some(Val::Bool(a >= b)),
                "eq" => Some(Val::Bool(a == b)),
                "ne" => Some(Val::Bool(a != b)),
                _ => None,
            };
            if let Some(result) = result {
                return Ok(result);
            }
        }

        if args.len() >= 2
            && !self
                .native_core_shadows_ref()
                .shadows(&self.current_namespace, function_name)
            && let Some(hr) = native_numeric_call(function_name, args)
                .or_else(|| self.direct_call(function_name, args))
        {
            return match hr {
                crate::lang::hot::r#type::HotResult::Ok(val) => Ok(val),
                crate::lang::hot::r#type::HotResult::Err(err) => self.dispatch_hotlib_err(err),
            };
        }

        // Use unified function lookup - no more redundant fallback paths!
        self.unified_function_lookup(function_name, args)
    }

    /// `call(f, args)` or `apply(args, f)` on the function behind them, skipping
    /// the overload, which only hands on a function and a Vec. Anything else
    /// takes the full call, which checks it.
    fn direct_call(
        &mut self,
        function_name: &str,
        args: &[Val],
    ) -> Option<crate::lang::hot::r#type::HotResult<Val>> {
        use crate::lang::hot::coll::{PreparedFunction, prepare_function};
        let (function, items) = match (function_name, args) {
            ("call", [function, items]) => (function, items),
            ("apply", [items, function]) => (function, items),
            _ => return None,
        };
        if !matches!(items, Val::Vec(_))
            || matches!(prepare_function(function), PreparedFunction::Invalid)
        {
            return None;
        }
        Some(crate::lang::hot::lang::call(
            self,
            &[function.clone(), items.clone()],
        ))
    }

    /// Increment call function recursion depth and check for infinite recursion.
    /// Shares the same env-tunable limit as the general function-call cap.
    pub fn increment_call_depth(&mut self) -> VmResult<()> {
        let max_depth = max_recursion_depth();
        if self.call_function_depth >= max_depth {
            return Err(VmError::runtime(format!(
                "Call function recursion limit reached (depth {}, max {}). \
                 This indicates infinite recursion in the `call` dispatch path.",
                self.call_function_depth, max_depth,
            )));
        }
        self.call_function_depth += 1;
        tracing::trace!(
            "Call function depth incremented to {}",
            self.call_function_depth
        );
        Ok(())
    }

    /// Decrement call function recursion depth
    pub fn decrement_call_depth(&mut self) {
        if self.call_function_depth > 0 {
            self.call_function_depth -= 1;
            tracing::trace!(
                "Call function depth decremented to {}",
                self.call_function_depth
            );
        }
    }

    /// Public helper to find best user function overload for `call` and for
    /// callbacks, which dispatch on the argument types as a direct call does:
    /// `Ok(None)` when no compiled function has the name, and the error of a
    /// call no overload accepts, as a direct call fails.
    pub fn find_best_user_function_overload(
        &mut self,
        function_name: &str,
        args: &[Val],
    ) -> VmResult<Option<u32>> {
        self.ready_to_look_up(function_name);
        let Some(function_id) = self.find_best_function_overload(function_name, args) else {
            return Ok(None);
        };
        Ok(Some(
            self.overload_for_args(function_id, args)?
                .unwrap_or(function_id),
        ))
    }

    /// Public helper to execute a compiled user function by id for `call`,
    /// and for callbacks. Their arguments get the implicit arrows a direct
    /// call's do.
    pub fn execute_compiled_user_function(
        &mut self,
        function_id: u32,
        args: &[Val],
    ) -> VmResult<Val> {
        let coerced = self.coerce_args_of_value_call(function_id, args)?;
        self.execute_user_function(function_id, coerced.as_deref().unwrap_or(args).into())
    }

    /// Run `function_id` on arguments the caller has already coerced
    /// (`coerce_call_args`) and gives up: coercing them again would find
    /// nothing to change.
    pub(crate) fn execute_coerced_user_function_owned(
        &mut self,
        function_id: u32,
        args: Vec<Val>,
    ) -> VmResult<Val> {
        self.execute_user_function(function_id, CallArgs::Given(args))
    }

    /// Call a function bypassing unified_function_lookup to avoid recursion
    /// This is specifically for the call_vm_aware function to avoid infinite recursion
    pub fn call_function_bypassing_unified_lookup(
        &mut self,
        function_name: &str,
        args: &[Val],
    ) -> VmResult<Val> {
        tracing::trace!(
            "VM: Bypassing unified lookup for '{}' with {} args",
            function_name,
            args.len()
        );
        self.ready_to_look_up(function_name);

        // 1. Try user-defined functions first (compiled Hot functions)
        if let Some(function_id) = self.find_best_function_overload(function_name, args) {
            tracing::trace!(
                "Found user-defined function '{}' with ID {}",
                function_name,
                function_id
            );
            let function_id = self
                .overload_for_args(function_id, args)?
                .unwrap_or(function_id);
            return self.execute_user_function(function_id, args.into());
        }

        // 2. Try hotlib functions, but SKIP the call function to avoid recursion
        if function_name != "::hot::lang/call" {
            let _native_scope = self.guard_native(function_name, args)?;
            let hotlib_map = crate::lang::hot::get_hotlib_map();
            if let Some(lib_fn) = hotlib_map.get(function_name) {
                tracing::trace!("Found hotlib function: '{}'", function_name);
                match lib_fn {
                    crate::lang::hot::HotLibFn::LibFn(func) => {
                        tracing::trace!("Calling regular hotlib function: '{}'", function_name);
                        match func(args) {
                            crate::lang::hot::r#type::HotResult::Ok(val) => return Ok(val),
                            crate::lang::hot::r#type::HotResult::Err(err) => {
                                return self.dispatch_hotlib_err(err);
                            }
                        }
                    }
                    crate::lang::hot::HotLibFn::VmAwareFn(func)
                    | crate::lang::hot::HotLibFn::VmAwareJitFn(func, _) => {
                        tracing::trace!("Calling VM-aware hotlib function: '{}'", function_name);
                        match func(self, args) {
                            crate::lang::hot::r#type::HotResult::Ok(val) => return Ok(val),
                            crate::lang::hot::r#type::HotResult::Err(err) => {
                                return self.dispatch_hotlib_err(err);
                            }
                        }
                    }
                }
            }
        }

        // Function not found
        Err(VmError::runtime(format!(
            "Function '{}' not found in user-defined functions or hotlib functions",
            function_name
        )))
    }

    /// Call a function value (namespace reference, function reference, etc.)
    pub(crate) fn call_function_value(
        &mut self,
        function_val: &Val,
        args: &[Val],
    ) -> VmResult<Val> {
        match function_val {
            Val::Box(boxed) => {
                // Handle boxed callable values
                // 1) LambdaInfo: execute directly
                if boxed
                    .as_any()
                    .downcast_ref::<crate::lang::bytecode::LambdaInfo>()
                    .is_some()
                {
                    tracing::trace!("VM: Calling boxed lambda directly via execute_lambda");
                    return self.execute_lambda(function_val, args);
                }

                // 2) FunctionRef: dispatch by qualified/unqualified name
                if let Some(function_ref) = boxed
                    .as_any()
                    .downcast_ref::<crate::lang::runtime::function_ref::FunctionRef>(
                ) {
                    let function_name = function_ref.name();
                    tracing::trace!("VM: Calling boxed function reference: {}", function_name);
                    self.ready_to_look_up(function_name);

                    // Prefer compiled Hot function overloads if available (e.g., type constructors)
                    if let Some(function_id) = self.find_best_function_overload(function_name, args)
                    {
                        tracing::trace!(
                            "VM: Dispatching to compiled user function for '{}' (ID: {})",
                            function_name,
                            function_id
                        );
                        // An arity match ignores the argument types; prefer the
                        // overload that fits them, as a direct call does.
                        let function_id = self
                            .overload_for_args(function_id, args)?
                            .unwrap_or(function_id);
                        return self.execute_compiled_user_function(function_id, args);
                    }

                    if function_name.starts_with("::") && function_name.contains('/') {
                        return self.execute_function_call_by_qualified_name(function_name, args);
                    } else {
                        return self.execute_function_call_by_name(function_name, args);
                    }
                }

                // 3) Fallback: an enum by its name; anything else by what it
                // prints as (legacy behavior)
                let function_name =
                    match boxed.as_any().downcast_ref::<crate::lang::refs::TypeRef>() {
                        Some(type_ref) => type_ref.name.clone(),
                        None => boxed.to_string(),
                    };
                tracing::trace!(
                    "VM: Calling boxed value via stringified reference: {}",
                    function_name
                );
                if function_name.starts_with("::") && function_name.contains('/') {
                    self.execute_function_call_by_qualified_name(&function_name, args)
                } else {
                    self.execute_function_call_by_name(&function_name, args)
                }
            }
            Val::Map(map) => {
                // FunctionAlias: `{$type: "::hot::type/FunctionAlias", $target: <name>}`
                if let Some(Val::Str(type_name)) = map.get(&Val::from("$type"))
                    && &**type_name == "::hot::type/FunctionAlias"
                    && let Some(Val::Str(target_function)) = map.get(&Val::from("$target"))
                {
                    tracing::trace!("VM: Calling function alias -> {}", target_function);
                    if target_function.starts_with("::") && target_function.contains('/') {
                        return self.execute_function_call_by_qualified_name(target_function, args);
                    } else {
                        return self.execute_function_call_by_name(target_function, args);
                    }
                }

                // Typed `Fn` value: `{$type: "::hot::type/Fn", $val: <callable>}`. This is the
                // shape produced when a function value is stored in a struct field declared
                // `Fn` / `Fn?` (or any `Fn`-typed slot). Without this branch, calling a local
                // that was loaded from such a field — e.g. `f h.body; f(args)` where `body:
                // Fn?` — fell through to the "non-callable" default and returned `Val::Null`,
                // which presented to the user as a function silently producing null.
                if crate::val::tagged_type_name(map) == Some("::hot::type/Fn")
                    && let Some(inner) = map.get(&Val::from("$val"))
                {
                    tracing::trace!("VM: Unwrapping typed Fn value and recursing");
                    return self.call_function_value(&inner.clone(), args);
                }

                Ok(self.not_callable(function_val))
            }
            Val::Str(function_name) => {
                // String function name - call directly
                tracing::trace!("VM: Calling string function name: {}", function_name);
                if function_name.starts_with("::") && function_name.contains('/') {
                    self.execute_function_call_by_qualified_name(function_name, args)
                } else {
                    self.execute_function_call_by_name(function_name, args)
                }
            }
            _ => Ok(self.not_callable(function_val)),
        }
    }

    /// The Err a call gets when the value it calls isn't a function, as a
    /// native's type error does.
    fn not_callable(&self, value: &Val) -> Val {
        let type_path = self.get_value_type_path(value);
        let type_name = type_path.strip_prefix("::hot::type/").unwrap_or(&type_path);
        Val::err(Val::from(format!(
            "Cannot call a value of type {type_name}"
        )))
    }

    /// Whether a compiled function named `name` takes a call with as many
    /// arguments as `args`.
    pub(crate) fn takes_args(&mut self, name: &str, args: &[Val]) -> bool {
        self.ready_to_look_up(name);
        self.find_best_function_overload(name, args).is_some()
    }

    /// Find the best matching function overload based on arity and type compatibility
    /// This implements Hot's function overload resolution algorithm
    fn find_best_function_overload(&self, function_name: &str, args: &[Val]) -> Option<FunctionId> {
        debug_assert!(
            !self.is_left_out(function_name) || !self.can_run_whole_program(),
            "{function_name} is looked up without `ready_to_look_up`"
        );
        let arity = args.len();

        // Check if the function name already includes an arity suffix (e.g., "func/0")
        if function_name.matches('/').count() >= 2
            && function_name
                .chars()
                .last()
                .is_some_and(|c| c.is_ascii_digit())
        {
            // Function name already has arity suffix - try direct lookup first
            if let Some(&function_id) = self.function_mapping.get(function_name) {
                tracing::trace!(
                    "VM: Found direct match for arity-suffixed function '{}'",
                    function_name
                );
                return Some(function_id);
            }
        }

        // 1. Try exact signature match with type information (most specific):
        // `name/arity:T1,T2`, built in one buffer whose `name/arity` prefix
        // is the arity key below.
        let mut digits = [0u8; 20];
        let arity_digits = int_digits(arity as i64, &mut digits);
        let mut type_signature =
            String::with_capacity(function_name.len() + arity_digits.len() + 2 + args.len() * 8);
        type_signature.push_str(function_name);
        type_signature.push('/');
        type_signature.push_str(arity_digits);
        let arity_key_len = type_signature.len();
        type_signature.push(':');
        for (i, arg) in args.iter().enumerate() {
            if i > 0 {
                type_signature.push(',');
            }
            type_signature.push_str(Self::val_type_name(arg));
        }
        tracing::trace!(
            "VM: Looking for exact type match with signature '{}'",
            type_signature
        );
        if let Some(&function_id) = self.function_mapping.get(&type_signature) {
            tracing::trace!(
                "VM: Found exact type match for '{}' with signature '{}'",
                function_name,
                type_signature
            );
            return Some(function_id);
        } else if tracing::enabled!(tracing::Level::TRACE) {
            // A scan of every mapping: only when it will be logged, as this
            // runs on each call by name to a function with union parameters.
            tracing::trace!(
                "VM: No exact type match found for signature '{}'. Available function mappings with similar names:",
                type_signature
            );
            for (key, _) in self.function_mapping.iter() {
                if key.starts_with(function_name) {
                    tracing::trace!("  Available: '{}'", key);
                }
            }
        }

        // 2. Try arity-only match (fallback for functions without specific type constraints)
        let arity_key = &type_signature[..arity_key_len];
        if let Some(&function_id) = self.function_mapping.get(arity_key) {
            tracing::trace!(
                "VM: Found arity match for '{}' with key '{}'",
                function_name,
                arity_key
            );
            return Some(function_id);
        }

        if let Some(&known) = self.variadic_memo.borrow().get(arity_key) {
            return known;
        }
        let variadic = self.variadic_overload(function_name, arity);
        memoize(&self.variadic_memo, arity_key, variadic);
        variadic
    }

    /// The variadic function `function_name` a call with `arity` arguments
    /// takes when none is registered with that arity.
    fn variadic_overload(&self, function_name: &str, arity: usize) -> Option<FunctionId> {
        // 1. If called with more args than registered, try lower arities
        // E.g., calling or(a, b, c) with 3 args should match or/2 if it's variadic
        if arity > 1 {
            for try_arity in (1..arity).rev() {
                let variadic_key = format!("{}/{}", function_name, try_arity);
                if let Some(&function_id) = self.function_mapping.get(&variadic_key) {
                    // Verify this function is actually variadic
                    if let Some(fn_info) = self.program.functions.get(function_id as usize)
                        && fn_info.is_variadic
                    {
                        tracing::trace!(
                            "VM: Found variadic function for '{}' with key '{}' (call arity: {})",
                            function_name,
                            variadic_key,
                            arity
                        );
                        return Some(function_id);
                    }
                }
            }
        }

        // 2. If called with fewer args, try higher arities
        // E.g., calling concat(a, b) with 2 args should match concat/3 if it's variadic
        // (the variadic parameter gets an empty vec or the remaining args)
        // Try a reasonable range of higher arities (up to 10)
        for try_arity in (arity + 1)..=(arity + 10) {
            let variadic_key = format!("{}/{}", function_name, try_arity);
            if let Some(&function_id) = self.function_mapping.get(&variadic_key) {
                // Verify this function is actually variadic
                if let Some(fn_info) = self.program.functions.get(function_id as usize)
                    && fn_info.is_variadic
                {
                    // Check that the call arity is at least the minimum required
                    // (all non-variadic params must be provided)
                    let min_arity = fn_info.param_names.len().saturating_sub(1);
                    if arity >= min_arity {
                        tracing::trace!(
                            "VM: Found variadic function for '{}' with key '{}' (call arity: {}, func arity: {}, min: {})",
                            function_name,
                            variadic_key,
                            arity,
                            try_arity,
                            min_arity
                        );
                        return Some(function_id);
                    }
                }
            }
        }

        // No name-only fallback - function overloading requires explicit arity/type matching
        // (Variadic functions are handled above; non-variadic must match exactly)
        None
    }

    /// Get the type name of a Val for function overload resolution
    fn get_val_type_name(&self, val: &Val) -> String {
        Self::val_type_name(val).to_string()
    }

    /// [`Self::get_val_type_name`], read where it is.
    fn val_type_name(val: &Val) -> &str {
        match val {
            Val::Str(_) => "Str",
            Val::Int(_) => "Int",
            Val::Dec(_) => "Dec",
            Val::Bool(_) => "Bool",
            Val::Vec(_) => "Vec",
            Val::Map(map) => {
                if let Some(type_name) = crate::val::hot_tag(map) {
                    // Extract just the type name from "::namespace/TypeName"
                    match type_name.rfind('/') {
                        Some(slash_pos) => &type_name[slash_pos + 1..],
                        None => type_name,
                    }
                } else {
                    "Map"
                }
            }
            Val::Bytes(_) => "Bytes",
            Val::Byte(_) => "Byte",
            Val::Null => "Null",
            Val::Box(_) => "Any", // Boxed values are treated as Any for now
        }
    }

    /// Get the full type path for a value (for match flow type checking)
    /// Returns paths like "::hot::type/Int", "::hot::type/Result.Ok", etc.
    pub fn get_value_type_path(&self, val: &Val) -> String {
        match val {
            Val::Str(_) => "::hot::type/Str".to_string(),
            Val::Int(_) => "::hot::type/Int".to_string(),
            Val::Dec(_) => "::hot::type/Dec".to_string(),
            Val::Bool(_) => "::hot::type/Bool".to_string(),
            Val::Null => "::hot::type/Null".to_string(),
            Val::Vec(_) => "::hot::type/Vec".to_string(),
            Val::Byte(_) => "::hot::type/Byte".to_string(),
            Val::Bytes(_) => "::hot::type/Bytes".to_string(),
            Val::Map(map) => {
                if let Some(type_str) = crate::val::hot_tag(map) {
                    type_str.to_owned()
                } else {
                    // Plain map
                    "::hot::type/Map".to_string()
                }
            }
            Val::Box(boxed) => {
                // Check for function ref, namespace ref, lambda, etc.
                if boxed
                    .as_any()
                    .downcast_ref::<crate::lang::runtime::function_ref::FunctionRef>()
                    .is_some()
                {
                    "::hot::type/Fn".to_string()
                } else if boxed
                    .as_any()
                    .downcast_ref::<crate::lang::refs::NamespaceRef>()
                    .is_some()
                {
                    "::hot::type/Namespace".to_string()
                } else if boxed
                    .as_any()
                    .downcast_ref::<crate::lang::bytecode::LambdaInfo>()
                    .is_some()
                {
                    "::hot::type/Fn".to_string()
                } else if boxed
                    .as_any()
                    .downcast_ref::<crate::lang::hot::iter::IteratorBox>()
                    .is_some()
                {
                    "::hot::iter/Iter".to_string()
                } else {
                    "::hot::type/Any".to_string()
                }
            }
        }
    }

    /// Look up the declared parameter types for `function_id` by reverse-
    /// scanning `function_mapping` for a typed signature key (`name/N:T...`)
    /// that maps to this id. Caches the result (including `None` misses) so
    /// the O(N) scan runs at most once per function.
    ///
    /// Used by the `CallUserFunction` opcode handler to decide whether the
    /// pre-resolved static dispatch needs implicit coercion at runtime —
    /// the compiler picks `function_id` from the arity-only key when arg
    /// types aren't statically known, so the typed param info has to be
    /// recovered here.
    fn lookup_typed_param_signature(
        &mut self,
        function_id: FunctionId,
    ) -> Option<TakenTable<[String]>> {
        if let Some(cached) = self.coercion_param_cache.get(&function_id) {
            return cached.clone();
        }
        let tables = Arc::clone(&self.dispatch_tables);
        let known = tables.param_types.read().get(&function_id).cloned();
        let types = known.unwrap_or_else(|| {
            let types = self.read_typed_param_signature(function_id);
            tables
                .param_types
                .write()
                .insert(function_id, types.clone());
            types
        });
        let types = types.map(std::rc::Rc::new);
        self.coercion_param_cache.insert(function_id, types.clone());
        types
    }

    fn read_typed_param_signature(&self, function_id: FunctionId) -> Option<Arc<[String]>> {
        for (key, &fid) in self.function_mapping.iter() {
            if fid != function_id {
                continue;
            }
            if let Some(types_str) = signature_key_types(key) {
                let types = split_param_types(types_str);
                // Skip pure-`Any` signatures — they don't constrain dispatch
                // and would always "match" any arg, causing useless work.
                if types.iter().all(|t| t == "Any") {
                    continue;
                }
                let namespace = self
                    .program
                    .functions
                    .get(function_id as usize)
                    .map_or("", |info| info.namespace.as_str());
                return Some(
                    types
                        .iter()
                        .map(|written| self.param_type_path(namespace, written))
                        .collect(),
                );
            }
        }
        None
    }

    /// A parameter's written type as the qualified path arrows register under,
    /// resolved the way the compiler resolves an arrow's target: a short name
    /// means something only in the function's `namespace`, and a qualified one
    /// may name a type its namespace imports. The compiler has already resolved
    /// namespace aliases. Unions, generics and nullables are no arrow's target,
    /// so they stay as written.
    fn param_type_path(&self, namespace: &str, written: &str) -> String {
        if written == "Any" || written.contains(['<', '|', '?', ' ']) {
            return written.to_owned();
        }
        let (scope, unscoped) = match written.rsplit_once('/') {
            Some((scope, unscoped)) => (scope, unscoped),
            None => (namespace, written),
        };
        let (name, variant) = match unscoped.split_once('.') {
            Some((name, variant)) => (name, Some(variant)),
            None => (unscoped, None),
        };
        let local = format!("{scope}/{name}");
        let variables = self
            .program
            .namespaces
            .namespaces
            .get(scope)
            .map(|info| &info.variables);
        let path = if variables.is_some_and(|vars| vars.contains_key(&local)) {
            local
        } else if let Some(imported) = variables.and_then(|vars| vars.get(name)) {
            imported.name.clone()
        } else if let Some(core) = self
            .core_variables
            .get(name)
            .filter(|_| !written.starts_with("::"))
        {
            format!("{}/{}", core.namespace_path, name)
        } else {
            local
        };
        match variant {
            Some(variant) => format!("{path}.{variant}"),
            None => path,
        }
    }

    /// The same-arity overload set `function_id` belongs to: the overloads
    /// registered under its `name/N` key prefix. `None` for the common case of
    /// a function without same-arity siblings, and for variadic functions.
    /// Cached per function.
    fn overload_set(&mut self, function_id: FunctionId) -> Option<TakenTable<OverloadSet>> {
        if let Some(cached) = self.overload_set_cache.get(&function_id) {
            return cached.clone();
        }
        let tables = Arc::clone(&self.dispatch_tables);
        let known = tables.overload_sets.read().get(&function_id).cloned();
        let set = known.unwrap_or_else(|| {
            self.sorted_key_indices();
            let set = self.build_overload_set(function_id).map(Arc::new);
            tables
                .overload_sets
                .write()
                .insert(function_id, set.clone());
            set
        });
        let set = set.map(std::rc::Rc::new);
        self.overload_set_cache.insert(function_id, set.clone());
        set
    }

    /// The indices of `function_mapping`'s keys in sorted order, where the
    /// keys sharing a prefix are contiguous.
    fn sorted_key_indices(&mut self) -> Arc<Vec<usize>> {
        if let Some(order) = &self.sorted_key_indices {
            return Arc::clone(order);
        }
        let mapping = &self.function_mapping;
        let mut order: Vec<usize> = (0..mapping.len()).collect();
        order.sort_unstable_by(|&a, &b| {
            let key = |i| mapping.get_index(i).map(|(key, _)| key.as_str());
            key(a).cmp(&key(b))
        });
        let order = Arc::new(order);
        self.sorted_key_indices = Some(Arc::clone(&order));
        order
    }

    fn build_overload_set(&mut self, function_id: FunctionId) -> Option<OverloadSet> {
        // A function declared in a body, or in a block at the top of a
        // namespace, is registered under a name of its own (`::ns/h@f`,
        // `::ns/h@1`). A block function's signatures also have keys of the
        // name it is written with, where it shadows a top-level function of
        // that name: it never shares a set with them, and they never
        // dispatch to it.
        let local = self.program.local_functions.contains(&function_id);
        let info = self.program.functions.get(function_id as usize)?;
        let variadic = info.is_variadic;
        let arity = info.arity as usize;
        let prefix = format!("{}/{}", info.name, arity);
        // Declared types per overload, from its longest typed key: the
        // signature as written (constructors also register a key that keeps
        // only the first member of a union).
        let order = self
            .sorted_key_indices
            .as_deref()
            .map_or(&[][..], Vec::as_slice);
        let key_at = |i: usize| self.function_mapping.get_index(i);
        let start = order
            .partition_point(|&i| key_at(i).is_some_and(|(key, _)| key.as_str() < prefix.as_str()));
        let mut typed: IndexMap<FunctionId, &str> = IndexMap::new();
        let mut arity_key_owner = None;
        for &i in &order[start..] {
            let Some((key, &id)) = key_at(i) else {
                continue;
            };
            // Keys with this prefix are contiguous in sorted order.
            let Some(rest) = key.strip_prefix(prefix.as_str()) else {
                break;
            };
            if rest.is_empty() {
                arity_key_owner = Some(id);
            } else if let Some(types) = rest.strip_prefix(':') {
                let entry = typed.entry(id).or_insert(types);
                if types.len() > entry.len() {
                    *entry = types;
                }
            }
        }
        // An untyped overload has no typed key; it owns the arity-only key.
        let untyped = arity_key_owner.filter(|id| !typed.contains_key(id));
        let declared: Vec<(FunctionId, Vec<String>)> = typed
            .iter()
            .map(|(&id, types)| {
                let params = split_top_level(types, ',')
                    .into_iter()
                    .map(|t| t.trim().to_string())
                    .collect();
                (id, params)
            })
            .chain(untyped.map(|id| (id, vec!["Any".to_string(); arity])))
            .collect();
        let mut candidates = Vec::new();
        for (id, param_types) in declared {
            if self.program.local_functions.contains(&id) != local {
                continue;
            }
            let Some(overload) = self.program.functions.get(id as usize) else {
                continue;
            };
            if overload.is_variadic != variadic || param_types.len() != arity {
                continue;
            }
            let namespace = overload.namespace.clone();
            let lazy_params = overload.lazy_params.clone();
            let mut resolved = Vec::with_capacity(param_types.len());
            let mut tested = Vec::with_capacity(param_types.len());
            let mut contents = Vec::with_capacity(param_types.len());
            for declared in &param_types {
                let (param, members) = self.dispatch_param_type(&namespace, declared);
                resolved.push(param);
                tested.push(members);
                contents.push(self.contents_type(&namespace, declared));
            }
            candidates.push(OverloadCandidate {
                function_id: id,
                param_types: resolved,
                tested,
                contents,
                lazy_params,
            });
        }
        candidates.sort_by_key(|c| c.function_id);
        candidates.dedup_by_key(|c| c.function_id);
        let belongs = candidates.iter().any(|c| c.function_id == function_id);
        let tested = candidates
            .iter()
            .any(|c| c.tested.iter().any(|members| !members.is_empty()));
        let by_contents = (0..arity).any(|param| {
            let collections = || {
                candidates
                    .iter()
                    .filter_map(move |c| c.contents.get(param))
                    .flat_map(|declared| &declared.collections)
            };
            ["Vec", "Map"].into_iter().any(|name| {
                let mut same = collections().filter(|(kind, _)| *kind == name);
                same.next()
                    .is_some_and(|first| same.any(|other| other != first))
            })
        });
        (candidates.len() > 1 && belongs).then_some(OverloadSet {
            prefix,
            arity,
            variadic,
            candidates,
            tested,
            by_contents,
        })
    }

    /// The declared type `written` with what it says of a collection's
    /// contents, resolved in `namespace` (see `ContentsType`).
    fn contents_type(&mut self, namespace: &str, written: &str) -> ContentsType {
        let (param, tested) = self.dispatch_param_type(namespace, written);
        let mut collections = Vec::new();
        for member in split_top_level(written.trim().trim_end_matches('?'), '|') {
            let member = member.trim();
            let (path, arguments) = match member.split_once('<') {
                Some((path, rest)) => (path, rest.strip_suffix('>').unwrap_or(rest)),
                None => (member, ""),
            };
            let name = match builtin_type_name(path.trim()) {
                Some("Vec") => "Vec",
                Some("Map") => "Map",
                _ => continue,
            };
            let arguments = split_top_level(arguments, ',')
                .into_iter()
                .map(str::trim)
                .filter(|argument| !argument.is_empty())
                .map(|argument| self.contents_type(namespace, argument))
                .collect();
            collections.push((name, arguments));
        }
        ContentsType {
            param,
            tested,
            collections,
        }
    }

    /// How well `declared` takes what the collection `value` holds: the rank
    /// of the item it takes worst (see `overload_param_rank`), `None` when it
    /// refuses one, and 0 for a value that holds nothing, or is no collection
    /// of a type `declared` names.
    fn contents_rank(&mut self, declared: &ContentsType, value: &Val) -> VmResult<Option<u32>> {
        let held = match value {
            Val::Map(map) if crate::val::is_result_wrapper(map, "::hot::type/Result.Ok") => {
                map.get(static_key!("$val")).unwrap_or(&Val::Null)
            }
            _ => value,
        };
        let (name, keys, items): (_, Vec<&Val>, Vec<&Val>) = match held {
            Val::Vec(items) => ("Vec", Vec::new(), items.iter().collect()),
            Val::Map(entries) if crate::val::hot_tag(entries).is_none() => {
                ("Map", entries.keys().collect(), entries.values().collect())
            }
            _ => return Ok(Some(0)),
        };
        let mut best = None;
        let mut names_it = false;
        for (kind, arguments) in &declared.collections {
            if *kind != name {
                continue;
            }
            names_it = true;
            let (key, item) = match arguments.as_slice() {
                [key, item] => (Some(key), Some(item)),
                [item] => (None, Some(item)),
                _ => (None, None),
            };
            let mut worst = Some(0);
            for (declared, values) in [(key, &keys), (item, &items)] {
                worst = match (worst, self.worst_item_rank(declared, values)?) {
                    (Some(a), Some(b)) => Some(a.max(b)),
                    _ => None,
                };
            }
            best = match (best, worst) {
                (Some(a), Some(b)) => Some(u32::min(a, b)),
                (a, b) => a.or(b),
            };
        }
        Ok(if names_it { best } else { Some(0) })
    }

    /// The rank of the one of `values` that `declared` takes worst, `None`
    /// when it refuses one. A collection written without a type for them
    /// takes any.
    fn worst_item_rank(
        &mut self,
        declared: Option<&ContentsType>,
        values: &[&Val],
    ) -> VmResult<Option<u32>> {
        let Some(declared) = declared else {
            return Ok(Some(if values.is_empty() {
                0
            } else {
                OVERLOAD_RANK_ANY
            }));
        };
        let by_type = declared.tested.is_empty() && declared.collections.is_empty();
        let mut worst = 0;
        let mut previous: Option<(std::borrow::Cow<'_, str>, ArgShape)> = None;
        for value in values {
            let kind = (Self::dispatch_type_name(value), self.dispatch_shape(value));
            // Most collections hold values of one type, which rank alike.
            if by_type && previous.as_ref() == Some(&kind) {
                continue;
            }
            let mut tests: AHashMap<&str, bool> = AHashMap::new();
            for member in &declared.tested {
                let passes = self
                    .attempt(|vm| vm.passes_constrained_type(value, member))?
                    .unwrap_or(false);
                tests.insert(member, passes);
            }
            let rank = overload_param_rank(
                &declared.param,
                &kind.0,
                kind.1,
                &RankTypes {
                    program: &self.program,
                    tested: &|member| tests.get(member).copied(),
                },
            );
            let inner = self.contents_rank(declared, value)?;
            let (Some(rank), Some(inner)) = (rank, inner) else {
                return Ok(None);
            };
            worst = worst.max(rank).max(inner);
            previous = Some(kind);
        }
        Ok(Some(worst))
    }

    /// A declared parameter type with each member of a union or nullable type
    /// resolved in the overload's `namespace`, for `overload_param_rank`, through
    /// any namespaces that re-export it: a value is tagged with the type's own
    /// path. Generic arguments play no part in dispatch and are dropped. A
    /// union of declared types is replaced by its members (unions are
    /// structural), and an alias by its target. Also returns the members
    /// tested against the argument: refinements, literal unions and aliases
    /// composed of them.
    fn dispatch_param_type(&mut self, namespace: &str, declared: &str) -> (String, Vec<String>) {
        let (body, nullable) = match declared.strip_suffix('?') {
            Some(body) => (body, "?"),
            None => (declared, ""),
        };
        let mut members = Vec::new();
        let mut tested = Vec::new();
        let mut nullable = nullable.to_string();
        for member in split_top_level(body, '|') {
            let written = member.split('<').next().unwrap_or(member).trim();
            let path = self.resolved_param_type_path(namespace, written);
            self.expand_dispatch_member(path, &mut members, &mut tested, &mut nullable, 0);
        }
        (format!("{}{nullable}", members.join(" | ")), tested)
    }

    /// `param_type_path` followed through the namespaces that re-export it,
    /// to the type's own path, which its values are tagged with.
    fn resolved_param_type_path(&self, namespace: &str, written: &str) -> String {
        // The cap only bounds imports that form a cycle.
        const MAX_REEXPORTS: usize = 16;
        let mut path = self.param_type_path(namespace, written);
        for _ in 0..MAX_REEXPORTS {
            let next = self.param_type_path(namespace, &path);
            if next == path {
                break;
            }
            path = next;
        }
        path
    }

    /// Add a qualified member of a declared parameter type to `members`,
    /// replacing a union of declared types by its members and an alias by
    /// its target; a member with a constraint of its own stays, in `tested`.
    fn expand_dispatch_member(
        &mut self,
        path: String,
        members: &mut Vec<String>,
        tested: &mut Vec<String>,
        nullable: &mut String,
        depth: usize,
    ) {
        use crate::lang::bytecode::TypeKind;
        // Only a type defined in terms of itself nests this deep.
        const MAX_DEPTH: usize = 16;
        let meta = self.program.type_meta.get(&path);
        let refined = meta.is_some_and(|meta| meta.refined);
        let kind = meta.map(|meta| meta.kind.clone());
        // A union of types (`Pos | Str`), an optional alias (`Pos?`,
        // `Draft?`) or an alias of a declared type (`AliasU type U`) with no
        // `where` of its own tests only its tested members: each member
        // ranks as it would on its own, and `"hi"` takes `Str` over
        // `Pos | Str`. A literal union is tested as a whole.
        let expands = !refined
            && match &kind {
                Some(TypeKind::Union { members: parts }) => !parts.iter().any(|part| {
                    split_top_level(part, '|')
                        .into_iter()
                        .any(|part| is_literal_type_member(part.trim().trim_end_matches('?')))
                }),
                Some(TypeKind::Alias { target }) => {
                    target.ends_with('?') || self.program.type_meta.contains_key(target.as_str())
                }
                _ => false,
            };
        if depth < MAX_DEPTH && !expands && self.is_tested_type(&path) {
            tested.push(path.clone());
            members.push(path);
            return;
        }
        match kind {
            Some(TypeKind::Union { members: parts }) if depth < MAX_DEPTH => {
                for part in parts {
                    for part in split_top_level(&part, '|') {
                        let part = part.trim();
                        let part = match part.strip_suffix('?') {
                            Some(inner) => {
                                *nullable = "?".to_string();
                                inner
                            }
                            None => part,
                        };
                        let part = part.split('<').next().unwrap_or(part).trim();
                        let part = if is_builtin_dispatch_type(part) || part == "Any" {
                            format!("::hot::type/{part}")
                        } else {
                            part.to_string()
                        };
                        self.expand_dispatch_member(part, members, tested, nullable, depth + 1);
                    }
                }
            }
            Some(TypeKind::Alias { target }) if depth < MAX_DEPTH => {
                // An optional alias (`OptDraft type Draft?`) names its target
                // with the `?`.
                let (inner, optional) = match target.strip_suffix('?') {
                    Some(inner) => (inner.to_string(), true),
                    None => (target, false),
                };
                // A built-in target is written bare (`Int?`, `Vec<Int>?`,
                // `Any?`); a declared one is qualified (`::hot::store/Map?`).
                let base = inner.split('<').next().unwrap_or(&inner).trim();
                let inner = if optional
                    && !base.starts_with("::")
                    && (is_builtin_dispatch_type(base) || base == "Any")
                {
                    format!("::hot::type/{base}")
                } else {
                    inner
                };
                if self.program.type_meta.contains_key(inner.as_str())
                    || (optional && inner.starts_with("::hot::type/"))
                {
                    if optional {
                        *nullable = "?".to_string();
                    }
                    self.expand_dispatch_member(inner, members, tested, nullable, depth + 1);
                } else {
                    members.push(path);
                }
            }
            _ => members.push(path),
        }
    }

    /// The type name overload dispatch matches declared parameter types
    /// against, and whether the value is structurally a Map: as
    /// `get_value_type_path` for a tagged value, as `get_val_type_name`
    /// otherwise, but boxed functions, namespaces and iterators are told apart
    /// so that `Fn` parameters can be selected. An Ok is matched
    /// by its value, which any parameter but a `Result` one receives; an Err
    /// matches `Result`, and isn't a Map.
    fn dispatch_type_name(val: &Val) -> std::borrow::Cow<'_, str> {
        let name = match val {
            Val::Str(_) => "Str",
            Val::Int(_) => "Int",
            Val::Dec(_) => "Dec",
            Val::Bool(_) => "Bool",
            Val::Vec(_) => "Vec",
            Val::Bytes(_) => "Bytes",
            Val::Byte(_) => "Byte",
            Val::Null => "Null",
            Val::Map(map) => match crate::val::hot_tag(map) {
                Some("::hot::type/Result.Ok") => {
                    return match map.get(static_key!("$val")) {
                        Some(value) => Self::dispatch_type_name(value),
                        None => std::borrow::Cow::Borrowed("Null"),
                    };
                }
                // A var-imported function or type is a function value.
                Some("::hot::type/FunctionAlias") => "Fn",
                Some(type_name) => return std::borrow::Cow::Borrowed(type_name),
                None => "Map",
            },
            Val::Box(boxed) => {
                let any = boxed.as_any();
                if any.is::<crate::lang::runtime::function_ref::FunctionRef>()
                    || any.is::<crate::lang::bytecode::LambdaInfo>()
                {
                    "Fn"
                } else if any.is::<crate::lang::refs::NamespaceRef>() {
                    "Namespace"
                } else if any.is::<crate::lang::hot::iter::IteratorBox>() {
                    "Iter"
                } else {
                    "Any"
                }
            }
        };
        std::borrow::Cow::Borrowed(name)
    }

    /// Whether a `Map` parameter takes `val` in overload dispatch, by the one
    /// `Map` rule (see `is_structural_map`). An Ok is read by its value.
    fn dispatch_is_map(&self, val: &Val) -> bool {
        match val {
            Val::Map(map) if crate::val::is_result_wrapper(map, "::hot::type/Result.Ok") => map
                .get(static_key!("$val"))
                .is_some_and(|value| self.dispatch_is_map(value)),
            _ => self.is_structural_map(val),
        }
    }

    /// What overload dispatch reads of `val` besides its type name.
    #[inline]
    fn dispatch_shape(&self, val: &Val) -> ArgShape {
        // The common arguments need no lookups: a plain Map is a Map, and
        // no other untagged value but a Dec has a shape.
        match val {
            Val::Map(map) if crate::val::hot_tag(map).is_none() => {
                return ArgShape {
                    map: true,
                    ..ArgShape::default()
                };
            }
            Val::Map(_) | Val::Dec(_) => {}
            _ => return ArgShape::default(),
        }
        // An Ok is read by its value, and a type over a built-in one by the
        // value it holds, as a built-in parameter receives it.
        let mut held = val;
        let mut tagged = false;
        for _ in 0..32 {
            let next = match held {
                Val::Map(map) if crate::val::is_result_wrapper(map, "::hot::type/Result.Ok") => {
                    match map.get(static_key!("$val")) {
                        Some(value) => value,
                        None => break,
                    }
                }
                Val::Map(_) => match self.newtype_inner(held) {
                    Some(inner) => {
                        tagged = true;
                        inner
                    }
                    None => break,
                },
                _ => break,
            };
            held = next;
        }
        ArgShape {
            map: matches!(val, Val::Map(_)) && self.dispatch_is_map(val),
            fractional: matches!(held, Val::Dec(d) if d.floor() != *d),
            holds_null: tagged && matches!(held, Val::Null),
        }
    }

    /// Runtime overload dispatch for a call resolved without the argument
    /// types. The compiler only knows literal argument types, so it falls back
    /// to the arity-only key (the untyped overload, else the one declared
    /// last), and name lookups ignore types entirely. Among the same-arity
    /// overloads, the one declared with exactly the runtime argument types
    /// wins, as it does at compile time; failing that, the most specific one
    /// that accepts them (a single type, then a union or nullable type, then
    /// `Any`). A declared arrow counts as accepting a tagged argument, behind
    /// every overload that takes it as it is, but ahead of a custom type it has
    /// nothing to do with. The resolved overload is kept on ties and when
    /// nothing else accepts the arguments. Implicit coercion then applies to
    /// whichever overload is called. Returns the overload to call instead, if
    /// any. When no overload accepts the arguments and the resolved one
    /// declares a type an argument isn't (a record, an enum, a variant), the
    /// call fails: that overload's parameter is not checked on entry.
    pub(crate) fn overload_for_args(
        &mut self,
        function_id: FunctionId,
        args: &[Val],
    ) -> VmResult<Option<FunctionId>> {
        let Some(set) = self.overload_set(function_id) else {
            return Ok(None);
        };
        let fits = if set.variadic {
            args.len() + 1 >= set.arity
        } else {
            args.len() == set.arity
        };
        if !fits {
            return Ok(None);
        }
        if set.tested {
            let names: Vec<std::borrow::Cow<'_, str>> =
                args.iter().map(Self::dispatch_type_name).collect();
            let shapes: Vec<ArgShape> = args.iter().map(|arg| self.dispatch_shape(arg)).collect();
            // Which arguments satisfy the tested members: the choice depends
            // on the values, so it isn't cached.
            let mut tests: AHashMap<(usize, String), bool> = AHashMap::new();
            let rest = set.arity.saturating_sub(1);
            for candidate in &set.candidates {
                for (i, arg) in args.iter().enumerate() {
                    let param = if set.variadic { i.min(rest) } else { i };
                    if candidate.lazy_params.get(param).copied().unwrap_or(false) {
                        continue;
                    }
                    for member in candidate.tested.get(param).into_iter().flatten() {
                        if tests.contains_key(&(i, member.clone())) {
                            continue;
                        }
                        let satisfied = self
                            .attempt(|vm| vm.passes_constrained_type(arg, member))?
                            .unwrap_or(false);
                        tests.insert((i, member.clone()), satisfied);
                    }
                }
            }
            let chosen = self.choose_overload(&set, function_id, &names, &shapes, &tests);
            return self.chosen_overload(&set, function_id, args, chosen);
        }
        // The choice depends only on each argument's type name and shape, so
        // a call seen before is answered without materializing them.
        let cache_key = {
            use std::hash::{Hash, Hasher};
            let mut hasher = ahash::AHasher::default();
            function_id.hash(&mut hasher);
            for arg in args {
                Self::dispatch_type_name(arg).hash(&mut hasher);
                self.dispatch_shape(arg).hash(&mut hasher);
            }
            hasher.finish()
        };
        let chosen = match self.overload_choice_cache.get(&cache_key) {
            Some(chosen) => chosen.clone(),
            None => {
                let names: Vec<std::borrow::Cow<'_, str>> =
                    args.iter().map(Self::dispatch_type_name).collect();
                let shapes: Vec<ArgShape> =
                    args.iter().map(|arg| self.dispatch_shape(arg)).collect();
                let chosen =
                    self.choose_overload(&set, function_id, &names, &shapes, &AHashMap::new());
                self.overload_choice_cache.insert(cache_key, chosen.clone());
                chosen
            }
        };
        self.chosen_overload(&set, function_id, args, chosen)
    }

    /// The overload to call instead of `function_id`, or the error of a call
    /// no overload accepts (`chosen` is `None`).
    fn chosen_overload(
        &mut self,
        set: &OverloadSet,
        function_id: FunctionId,
        args: &[Val],
        chosen: Option<OverloadChoice>,
    ) -> VmResult<Option<FunctionId>> {
        match chosen {
            Some(choice) => {
                let chosen = self.settle_by_contents(set, choice, args)?;
                Ok((chosen != function_id).then_some(chosen))
            }
            None => {
                let name = self
                    .program
                    .functions
                    .get(function_id as usize)
                    .map_or("?", |info| info.name.as_str());
                let names: Vec<std::borrow::Cow<'_, str>> =
                    args.iter().map(Self::dispatch_type_name).collect();
                let given: Vec<std::borrow::Cow<'_, str>> = names
                    .iter()
                    .map(|name| {
                        crate::lang::compiler::local_names::strip_local_owner(short_type_name(name))
                    })
                    .collect();
                Err(VmError::runtime(format!(
                    "No overload of `{}` with {} parameter(s) accepts ({})",
                    crate::lang::compiler::local_names::strip_local_owner(short_type_name(name)),
                    set.arity,
                    given.join(", ")
                )))
            }
        }
    }

    fn choose_overload(
        &self,
        set: &OverloadSet,
        function_id: FunctionId,
        names: &[std::borrow::Cow<'_, str>],
        shapes: &[ArgShape],
        tests: &AHashMap<(usize, String), bool>,
    ) -> Option<OverloadChoice> {
        // The call site evaluated its arguments for the resolved overload's
        // lazy parameters, so only a sibling that defers the same ones can
        // take them.
        let Some(resolved) = set.candidates.iter().find(|c| c.function_id == function_id) else {
            return Some(OverloadChoice::only(function_id));
        };
        let arrow_to = |name: &str, declared: &str| {
            is_tagged_dispatch_name(name)
                && self
                    .find_coercion_target(name, short_type_name(name), declared)
                    .is_some()
        };
        let rank = |i: usize, declared: &str, actual: &str, shape: ArgShape| {
            let tested = |member: &str| tests.get(&(i, member.to_string())).copied();
            overload_param_rank(
                declared,
                actual,
                shape,
                &RankTypes {
                    program: &self.program,
                    tested: &tested,
                },
            )
        };
        let fits: Vec<OverloadFit> = set
            .candidates
            .iter()
            .filter(|c| c.lazy_params == resolved.lazy_params)
            .filter_map(|c| c.fit(names, shapes, set.variadic, arrow_to, rank))
            .collect();
        let fit_of = |id: FunctionId| fits.iter().find(|fit| fit.function_id == id);
        let mut best = fit_of(function_id);
        for fit in &fits {
            if best.is_none_or(|best| {
                fit.rank < best.rank || (fit.rank == best.rank && fit.own_types && !best.own_types)
            }) {
                best = Some(fit);
            }
        }
        // The overload whose key spells the argument types settles a tie,
        // when each of its parameters declares its argument's own type: a
        // short name in that key may be a different type of the same name.
        let short_names: Vec<&str> = names.iter().map(|name| short_type_name(name)).collect();
        let exact_key = format!("{}:{}", set.prefix, short_names.join(","));
        if let Some(fit) = self
            .function_mapping
            .get(&exact_key)
            .and_then(|&id| fit_of(id))
            && best.is_none_or(|best| fit.rank <= best.rank)
            && set
                .candidates
                .iter()
                .find(|c| c.function_id == fit.function_id)
                .is_some_and(|c| {
                    names.iter().enumerate().all(|(i, name)| {
                        let param = if set.variadic {
                            i.min(c.param_types.len().saturating_sub(1))
                        } else {
                            i
                        };
                        c.param_types
                            .get(param)
                            .is_some_and(|declared| declared_type_matches(declared, name))
                    })
                })
        {
            best = Some(fit);
        }
        let Some(best) = best else {
            // No overload takes the arguments. An overload checks on entry a
            // parameter of built-in types (`Int`, `Str | Vec`, `Int?`), but
            // not one that names a declared type (`Adult`, `A | Int`), `Fn`
            // or a declared type that shares a built-in name
            // (`::hot::store/Map`): the call goes to the resolved overload,
            // or else the first, whose entry check refuses the arguments, and
            // halts when none would.
            let checks_entry = |candidate: &OverloadCandidate| {
                !candidate
                    .param_types
                    .iter()
                    .enumerate()
                    .any(|(param, declared)| {
                        let args: Vec<usize> =
                            if set.variadic && param + 1 == candidate.param_types.len() {
                                (param..names.len()).collect()
                            } else {
                                vec![param]
                            };
                        args.into_iter().any(|i| {
                            names.get(i).is_some_and(|name| {
                                !candidate.lazy_params.get(param).copied().unwrap_or(false)
                                    && rank(
                                        i,
                                        declared,
                                        name,
                                        shapes.get(i).copied().unwrap_or_default(),
                                    )
                                    .is_none()
                                    && !arrow_to(name, declared)
                                    && split_top_level(declared.trim_end_matches('?'), '|')
                                        .into_iter()
                                        .any(|member| {
                                            let path =
                                                member.split('<').next().unwrap_or(member).trim();
                                            !is_entry_checked_builtin(path)
                                        })
                            })
                        })
                    })
            };
            if checks_entry(resolved) {
                return Some(OverloadChoice::only(function_id));
            }
            return set
                .candidates
                .iter()
                .filter(|c| c.lazy_params == resolved.lazy_params)
                .find(|c| checks_entry(c))
                .map(|c| OverloadChoice::only(c.function_id));
        };
        // Reached by arrows alone, the arguments have no reason to prefer one
        // overload over another that is as good, so neither is picked.
        if best.rank >= OVERLOAD_RANK_ARROW
            && best.function_id != function_id
            && fits.iter().filter(|fit| fit.rank == best.rank).count() > 1
        {
            return Some(OverloadChoice::only(function_id));
        }
        if best.unknown {
            // A declared arrow says more than a type that may be an alias.
            let mut arrows = fits.iter().filter(|fit| fit.arrow && !fit.unknown);
            if let Some(first) = arrows.next() {
                let (lowest, count) = arrows.fold((first, 1), |(lowest, count), fit| {
                    match fit.rank.cmp(&lowest.rank) {
                        std::cmp::Ordering::Less => (fit, 1),
                        std::cmp::Ordering::Equal => (lowest, count + 1),
                        std::cmp::Ordering::Greater => (lowest, count),
                    }
                });
                if count == 1 {
                    return Some(OverloadChoice::only(lowest.function_id));
                }
            }
        }
        let tied: Vec<FunctionId> = fits
            .iter()
            .filter(|fit| set.by_contents && fit.rank == best.rank)
            .map(|fit| fit.function_id)
            .collect();
        Some(OverloadChoice {
            function_id: best.function_id,
            tied: (tied.len() > 1).then(|| tied.into()),
        })
    }

    /// The one of the overloads `choice` leaves equal whose collections take
    /// best what the arguments hold: `["a"]` takes `Vec<Str>` over
    /// `Vec<Int>`. Where that says nothing either, as of `[]`, the choice
    /// stands.
    fn settle_by_contents(
        &mut self,
        set: &OverloadSet,
        choice: OverloadChoice,
        args: &[Val],
    ) -> VmResult<FunctionId> {
        let Some(tied) = choice.tied else {
            return Ok(choice.function_id);
        };
        let mut ranks: Vec<(FunctionId, u32)> = Vec::with_capacity(tied.len());
        for candidate in &set.candidates {
            if !tied.contains(&candidate.function_id) {
                continue;
            }
            let mut total = Some(0u32);
            for (i, arg) in args.iter().enumerate() {
                let param = if set.variadic {
                    i.min(set.arity.saturating_sub(1))
                } else {
                    i
                };
                if candidate.lazy_params.get(param).copied().unwrap_or(false) {
                    continue;
                }
                let Some(declared) = candidate.contents.get(param) else {
                    continue;
                };
                let rank = self.contents_rank(declared, arg)?;
                total = total.zip(rank).map(|(total, rank)| total + rank);
            }
            ranks.push((candidate.function_id, total.unwrap_or(u32::MAX)));
        }
        let chosen = ranks.iter().find(|(id, _)| *id == choice.function_id);
        let mut best = chosen.copied().unwrap_or((choice.function_id, u32::MAX));
        // Of two others that are as good, the last one declared, as elsewhere.
        for &(id, rank) in &ranks {
            if rank < best.1 || (rank == best.1 && best.0 != choice.function_id) {
                best = (id, rank);
            }
        }
        Ok(best.0)
    }

    /// Compiled code makes self calls natively, skipping the runtime overload
    /// dispatch in `overload_for_args`. A function that calls itself while
    /// sharing its arity with sibling overloads therefore stays interpreted
    /// (marked do-not-JIT) so those calls keep dispatching on the runtime
    /// argument types.
    fn jit_blocked_by_overload_dispatch(&mut self, function_id: FunctionId) -> bool {
        if self.overload_set(function_id).is_none() {
            return false;
        }
        let program = Arc::clone(&self.program);
        let blocked = program
            .functions
            .get(function_id as usize)
            .is_some_and(|info| {
                Self::instructions_call_function(&program, &info.instructions, function_id, 0)
            });
        if blocked {
            self.jit.mark_do_not_jit(function_id);
        }
        blocked
    }

    /// Whether `instructions`, or a lambda or lazy thunk they load, call
    /// `function_id` directly (`CallUserFunction` or `TailCall`).
    fn instructions_call_function(
        program: &BytecodeProgram,
        instructions: &[Instruction],
        function_id: FunctionId,
        depth: usize,
    ) -> bool {
        // Lambda constants nest finitely; the cap only bounds pathological
        // bytecode.
        const MAX_LAMBDA_DEPTH: usize = 16;
        instructions.iter().any(|instruction| match instruction {
            Instruction::CallUserFunction {
                function_id: callee,
                ..
            }
            | Instruction::TailCall {
                function_id: callee,
                ..
            } => *callee == function_id,
            Instruction::LoadConst { constant, .. } if depth < MAX_LAMBDA_DEPTH => {
                match program.constants.get(*constant as usize) {
                    Some(Constant::Val(Val::Box(boxed))) => boxed
                        .as_any()
                        .downcast_ref::<crate::lang::bytecode::LambdaInfo>()
                        .is_some_and(|lambda| {
                            Self::instructions_call_function(
                                program,
                                &lambda.instructions,
                                function_id,
                                depth + 1,
                            )
                        }),
                    _ => false,
                }
            }
            _ => false,
        })
    }

    /// Run the registered `Source -> Target` arrow for a value tagged
    /// `existing`, when exactly one arrow from that source reaches the
    /// qualified `target` (or a variant of it); ambiguous matches return
    /// `None` rather than picking an arrow.
    fn coerce_tagged_via_arrow(
        &mut self,
        data: &Val,
        existing: &str,
        target: &str,
    ) -> VmResult<Option<Val>> {
        let src_short = existing.rsplit('/').next().unwrap_or(existing);
        let Some((source, target)) = self.find_coercion_target(existing, src_short, target) else {
            return Ok(None);
        };
        let Some(impl_name) = self.resolve_type_implementation(&source, &target) else {
            return Ok(None);
        };
        self.execute_function_call_by_qualified_name(&impl_name, std::slice::from_ref(data))
            .map(Some)
    }

    /// Look up a coercion arrow whose source type matches `src` and whose
    /// target type is either the qualified `tgt` exactly or a variant of it
    /// (`tgt.X`).
    /// Returns the actual target key (used to resolve the impl function via
    /// `resolve_type_implementation`) when exactly one such arrow exists.
    /// Multiple matches return `None` so the dispatcher can fall through
    /// rather than silently picking one.
    /// `src_full` is the value's qualified type path; the registry is keyed
    /// by scope-resolved qualified source names, so that match is
    /// authoritative. The short-name comparison serves only values carrying a
    /// short $type string: a qualified one is a different type from a
    /// same-named source in another namespace.
    fn find_coercion_target(
        &self,
        src_full: &str,
        src_short: &str,
        tgt: &str,
    ) -> Option<(String, String)> {
        let dotted_prefix = format!("{}.", tgt);
        let qualified = src_full.starts_with("::");
        let mut candidates = self.type_implementations.keys().filter(|(s, t)| {
            let source_matches = if qualified {
                s == src_full
            } else {
                s.rsplit('/').next().unwrap_or(s) == src_short
            };
            source_matches && (t == tgt || t.starts_with(&dotted_prefix))
        });
        let found = candidates.next()?;
        candidates.next().is_none().then(|| found.clone())
    }

    /// Implicit `Source -> Target` coercion at a static-dispatch call, for
    /// interpreted and compiled callers alike. An argument whose type differs
    /// from its parameter's goes through the unique arrow to that type, when
    /// there is one; any other argument passes unchanged. Errors from an arrow
    /// propagate to the caller — silent arrow-failure would surprise users who
    /// explicitly registered the conversion.
    pub(crate) fn coerce_call_args(
        &mut self,
        function_id: FunctionId,
        mut args: Vec<Val>,
    ) -> VmResult<Vec<Val>> {
        let Some(expected) = self.lookup_typed_param_signature(function_id) else {
            return Ok(args);
        };
        if expected.len() != args.len() {
            return Ok(args);
        }
        for (arg, param_type) in args.iter_mut().zip(expected.iter()) {
            if let Some(coerced) = self.coerce_call_arg(arg, param_type)? {
                *arg = coerced;
            }
        }
        Ok(args)
    }

    /// `coerce_call_args` for arguments held by reference, as a callback's are.
    /// `None` when they all pass unchanged, which is the usual case.
    fn coerce_args_of_value_call(
        &mut self,
        function_id: FunctionId,
        args: &[Val],
    ) -> VmResult<Option<Vec<Val>>> {
        let Some(expected) = self.lookup_typed_param_signature(function_id) else {
            return Ok(None);
        };
        if expected.len() != args.len() {
            return Ok(None);
        }
        let mut coerced_args = None;
        for (i, (arg, param_type)) in args.iter().zip(expected.iter()).enumerate() {
            if let Some(coerced) = self.coerce_call_arg(arg, param_type)? {
                coerced_args.get_or_insert_with(|| args.to_vec())[i] = coerced;
            }
        }
        Ok(coerced_args)
    }

    fn coerce_call_arg(&mut self, arg: &Val, param_type: &str) -> VmResult<Option<Val>> {
        // An exact number conversion ahead of the callee, so that compiled
        // code for the parameter's own type can take the call.
        if let Some(converted) = exact_number_for_param(arg, param_type) {
            return Ok(Some(converted));
        }
        self.run_implicit_arrow(arg, param_type)
    }

    /// The implicit arrows that can reach each of `function_id`'s parameters,
    /// by the rule in `implicit_arrow`: an untagged value of a builtin type
    /// doesn't convert to a builtin type. Read once, when it's compiled.
    fn param_arrows(&mut self, function_id: FunctionId) -> Vec<ParamArrows> {
        let Some(expected) = self.lookup_typed_param_signature(function_id) else {
            return Vec::new();
        };
        expected
            .iter()
            .map(|param_type| {
                let builtin = is_primitive_param_type(param_type);
                let variant = format!("{param_type}.");
                let reachable = self.type_implementations.keys().any(|(source, target)| {
                    (target == param_type || target.starts_with(&variant))
                        && !(builtin && is_primitive_param_type(source))
                });
                match (reachable, builtin) {
                    (false, _) => ParamArrows::None,
                    (true, true) => ParamArrows::FromTagged,
                    (true, false) => ParamArrows::FromAny,
                }
            })
            .collect()
    }

    /// `coerce_call_args` for one argument of a self tail call in compiled
    /// code, which goes on looping with what this returns. `None` when the
    /// argument passes unchanged.
    pub(crate) fn coerce_self_tail_arg(
        &mut self,
        function_id: FunctionId,
        index: usize,
        arg: &Val,
    ) -> VmResult<Option<Val>> {
        let Some(expected) = self.lookup_typed_param_signature(function_id) else {
            return Ok(None);
        };
        let Some(param_type) = expected.get(index) else {
            return Ok(None);
        };
        // Usually a tagged argument is already the parameter's type, on every
        // iteration of the loop. A compiled loop holds an Ok as it came, where
        // a call would have unwrapped it.
        let arg = match arg {
            Val::Map(map) => match crate::val::tagged_type_name(map) {
                Some(tag) if tag == param_type.as_str() => return Ok(None),
                Some("::hot::type/Result.Ok") if crate::val::is_tagged_wrapper(map) => {
                    map.get(&Val::from("$val")).unwrap_or(&Val::Null)
                }
                _ => arg,
            },
            _ => arg,
        };
        self.run_implicit_arrow(arg, param_type)
    }

    /// Whether a self call's argument needs `prepare_self_call_arg` beyond an
    /// arrow: usually not, as only a Result or a value read from meta does.
    pub(crate) fn self_call_arg_needs_preparing(&self, arg: &Val) -> bool {
        self.meta_calls_read.load(Ordering::Relaxed) || Self::is_result_shaped(arg)
    }

    /// One argument of a self call in compiled code, prepared as an
    /// interpreted call prepares it: `prepare_call_args` (Ok unwraps, Err
    /// halts with the parameter named, unless the parameter keeps its
    /// argument), then the implicit arrow `arrows` says can reach the
    /// parameter. `None` when the argument passes unchanged.
    pub(crate) fn prepare_self_call_arg(
        &mut self,
        function_id: FunctionId,
        index: usize,
        arg: &Val,
        arrows: ParamArrows,
    ) -> VmResult<Option<Val>> {
        let meta = self.meta_calls_read.load(Ordering::Relaxed);
        let prepared = if !self.self_call_arg_needs_preparing(arg) {
            None
        } else if self.program.keeps_param(function_id, index) {
            meta.then(|| self.resolve_call_arg(arg.clone()))
                .transpose()?
        } else if arg.is_err() {
            return Err(self.consume_err_for_function(function_id, index, arg));
        } else {
            Some(self.prepare_call_arg(arg.clone())?)
        };
        let arrow_input = prepared.as_ref().unwrap_or(arg);
        let coerced = self.self_call_arg_arrow(function_id, index, arrow_input, arrows)?;
        Ok(coerced.or(prepared))
    }

    /// The implicit arrow `arrows` says can reach parameter `index` of
    /// `function_id`, applied to an argument of a self call in compiled code
    /// that is prepared already. A call runs the arrows only once every
    /// argument is prepared, so a later argument's Err halts first. `None`
    /// when the argument passes unchanged.
    pub(crate) fn self_call_arg_arrow(
        &mut self,
        function_id: FunctionId,
        index: usize,
        arg: &Val,
        arrows: ParamArrows,
    ) -> VmResult<Option<Val>> {
        match arrows {
            ParamArrows::None => Ok(None),
            ParamArrows::FromTagged if !matches!(arg, Val::Map(_)) => Ok(None),
            _ => self.coerce_self_tail_arg(function_id, index, arg),
        }
    }

    /// `arg` converted by the implicit arrow to `param_type`, if there is one.
    fn run_implicit_arrow(&mut self, arg: &Val, param_type: &str) -> VmResult<Option<Val>> {
        let Some((source, target)) = self.implicit_arrow(arg, param_type) else {
            return Ok(None);
        };
        let Some(impl_name) = self.resolve_type_implementation(&source, &target) else {
            return Err(VmError::runtime_with_ip(
                format!(
                    "Implicit coercion referenced missing arrow {} -> {}",
                    source, target
                ),
                self.instruction_pointer,
            ));
        };
        self.execute_function_call_by_qualified_name(&impl_name, std::slice::from_ref(arg))
            .map(Some)
    }

    /// The arrow that implicitly coerces `arg` to `param_type` (qualified, from
    /// `lookup_typed_param_signature`), if any. Null
    /// is never coerced, and neither is a primitive to a primitive: those
    /// arrows back explicit calls like `Str(null)` and `Int("5")`, the same
    /// rule as `coercion_available` in the type checker.
    fn implicit_arrow(&mut self, arg: &Val, param_type: &str) -> Option<(String, String)> {
        let tag = match arg {
            Val::Map(map) => crate::val::tagged_type_name(map),
            _ => None,
        };
        if matches!(arg, Val::Null | Val::Box(_))
            || param_type == "Any"
            || (tag.is_none() && is_primitive_param_type(param_type))
        {
            return None;
        }
        let path;
        let source = match tag {
            Some(tag) => tag,
            None => {
                path = self.get_value_type_path(arg);
                path.as_str()
            }
        };
        if source == param_type {
            return None;
        }
        let short = source.rsplit('/').next().unwrap_or(source);
        if let Some(cached) = self
            .coercion_target_cache
            .get(source)
            .and_then(|targets| targets.get(param_type))
        {
            return cached.clone();
        }
        let found = self.find_coercion_target(source, short, param_type);
        self.coercion_target_cache
            .entry(source.to_owned())
            .or_default()
            .insert(param_type.to_owned(), found.clone());
        found
    }

    /// Execute a function call by qualified name (`::namespace/function`).
    ///
    /// Resolution: typed-signature match → arity match → variadic/hotlib
    /// fallbacks (all delegated through `find_best_function_overload`).
    ///
    /// Implicit `Source -> Target` coercion is **not** applied here. The
    /// per-call coercion happens in `coerce_call_args`, called by the
    /// `CallUserFunction` opcode handler and the JIT's call into the VM, and
    /// for calls through a function value, so
    /// that compiler-resolved static dispatch (where
    /// `function_id` may have been picked from the arity-only key)
    /// gets the same treatment without touching this dynamic path —
    /// adding coercion to the dynamic path here previously regressed
    /// union-typed built-ins like `slice` whose dispatch is shape-sensitive.
    fn execute_function_call_by_qualified_name(
        &mut self,
        qualified_name: &str,
        args: &[Val],
    ) -> VmResult<Val> {
        tracing::trace!(
            "VM: execute_function_call_by_qualified_name called with '{}' and {} args",
            qualified_name,
            args.len()
        );
        self.ready_to_look_up(qualified_name);

        // Try as compiled user function with signature-based resolution.
        // (Implicit coercion happens at the `CallUserFunction` opcode boundary
        // for compiled calls, and only there — see the opcode handler. This
        // path stays intentionally narrow to avoid regressing union-typed
        // built-in overloads like `slice` whose dispatch is shape-sensitive.)
        if let Some(function_id) = self.find_best_function_overload(qualified_name, args) {
            tracing::trace!(
                "VM: Arity/variadic match for '{}', function_id: {}",
                qualified_name,
                function_id
            );
            // An arity-only match ignores the argument types; prefer the
            // same-arity overload that fits them (no coercion here).
            let function_id = self
                .overload_for_args(function_id, args)?
                .unwrap_or(function_id);
            return self.execute_user_function(function_id, args.into());
        } else {
            tracing::trace!(
                "VM: No compiled user function overload found for '{}' with {} args",
                qualified_name,
                args.len()
            );
        }

        // Try as hotlib function via call-lib
        let _native_scope = self.guard_native(qualified_name, args)?;
        let hotlib_map = crate::lang::hot::get_hotlib_map();

        // Generic hotlib overload resolution: try type+arity and arity-specific keys first
        let arity = args.len();
        let arg_types: Vec<String> = args.iter().map(|a| self.get_val_type_name(a)).collect();
        let type_signature_key = format!("{}/{}:{}", qualified_name, arity, arg_types.join(","));
        if let Some(lib_fn) = hotlib_map.get(&type_signature_key) {
            return match lib_fn {
                crate::lang::hot::HotLibFn::LibFn(func) => {
                    tracing::trace!("VM: Calling hotlib overload: {}", type_signature_key);
                    match func(args) {
                        crate::lang::hot::r#type::HotResult::Ok(val) => Ok(val),
                        crate::lang::hot::r#type::HotResult::Err(err) => {
                            self.dispatch_hotlib_err(err)
                        }
                    }
                }
                crate::lang::hot::HotLibFn::VmAwareFn(func)
                | crate::lang::hot::HotLibFn::VmAwareJitFn(func, _) => {
                    tracing::trace!(
                        "VM: Calling VM-aware hotlib overload: {}",
                        type_signature_key
                    );
                    match func(self, args) {
                        crate::lang::hot::r#type::HotResult::Ok(val) => Ok(val),
                        crate::lang::hot::r#type::HotResult::Err(err) => {
                            self.dispatch_hotlib_err(err)
                        }
                    }
                }
            };
        }

        let arity_key = format!("{}/{}", qualified_name, arity);
        if let Some(lib_fn) = hotlib_map.get(&arity_key) {
            return match lib_fn {
                crate::lang::hot::HotLibFn::LibFn(func) => {
                    tracing::trace!("VM: Calling hotlib arity overload: {}", arity_key);
                    match func(args) {
                        crate::lang::hot::r#type::HotResult::Ok(val) => Ok(val),
                        crate::lang::hot::r#type::HotResult::Err(err) => {
                            self.dispatch_hotlib_err(err)
                        }
                    }
                }
                crate::lang::hot::HotLibFn::VmAwareFn(func)
                | crate::lang::hot::HotLibFn::VmAwareJitFn(func, _) => {
                    tracing::trace!("VM: Calling VM-aware hotlib arity overload: {}", arity_key);
                    match func(self, args) {
                        crate::lang::hot::r#type::HotResult::Ok(val) => Ok(val),
                        crate::lang::hot::r#type::HotResult::Err(err) => {
                            self.dispatch_hotlib_err(err)
                        }
                    }
                }
            };
        }

        if let Some(lib_fn) = hotlib_map.get(qualified_name) {
            match lib_fn {
                crate::lang::hot::HotLibFn::LibFn(func) => {
                    tracing::trace!("VM: Calling hotlib function: {}", qualified_name);
                    match func(args) {
                        crate::lang::hot::r#type::HotResult::Ok(val) => Ok(val),
                        crate::lang::hot::r#type::HotResult::Err(err) => {
                            self.dispatch_hotlib_err(err)
                        }
                    }
                }
                crate::lang::hot::HotLibFn::VmAwareFn(func)
                | crate::lang::hot::HotLibFn::VmAwareJitFn(func, _) => {
                    tracing::trace!("VM: Calling VM-aware hotlib function: {}", qualified_name);
                    match func(self, args) {
                        crate::lang::hot::r#type::HotResult::Ok(val) => Ok(val),
                        crate::lang::hot::r#type::HotResult::Err(err) => {
                            self.dispatch_hotlib_err(err)
                        }
                    }
                }
            }
        } else {
            Err(VmError::runtime_with_ip(
                self.no_function_message(qualified_name, arity),
                self.instruction_pointer,
            ))
        }
    }

    /// Why a call reached nothing: the function takes another number of
    /// arguments, as a spread or a function value can pass, or doesn't exist.
    fn no_function_message(&self, qualified_name: &str, arity: usize) -> String {
        if let Some(message) = self.arity_mismatch_message(qualified_name, arity) {
            return message;
        }
        let kind = self.program.type_meta.get(qualified_name).map(|m| &m.kind);
        if let Some(crate::lang::bytecode::TypeKind::Enum { variants }) = kind {
            let name = crate::lang::compiler::local_names::strip_local_owner(qualified_name);
            let example = variants
                .first()
                .map(|variant| format!(", such as '{name}.{variant}'"))
                .unwrap_or_default();
            return format!(
                "'{name}' is an enum, so its name can't be called to make a value: name one of its variants{example}"
            );
        }
        format!(
            "Qualified function '{qualified_name}' not found in compiled functions or hotlib functions"
        )
    }

    /// The error of a call that passes a type's constructor more arguments
    /// than it takes. Other functions are lenient about their argument
    /// counts here; a constructor would silently drop the extra ones.
    fn constructor_arity_error(&self, function_id: u32, arg_count: usize) -> Option<String> {
        let function = self.program.functions.get(function_id as usize)?;
        if function.is_variadic || arg_count <= function.arity as usize {
            return None;
        }
        let type_name = function.name.trim_end_matches("__compiled");
        if !self.program.type_meta.contains_key(type_name) {
            return None;
        }
        Some(
            self.arity_mismatch_message(&function.name, arg_count)
                .unwrap_or_else(|| {
                    format!(
                        "Function '{}' expects {} arguments, got {arg_count}",
                        crate::lang::compiler::local_names::strip_local_owner(&function.name),
                        function.arity
                    )
                }),
        )
    }

    /// What to say of a call that passes `arity` arguments to
    /// `qualified_name` when functions of that name exist and none takes
    /// that many. `None` when no function has the name.
    pub(crate) fn arity_mismatch_message(
        &self,
        qualified_name: &str,
        arity: usize,
    ) -> Option<String> {
        let mut counts: Vec<String> = self
            .program
            .functions
            .iter()
            .filter(|function| function.name == qualified_name)
            .map(|function| match function.is_variadic {
                true => format!("at least {}", function.arity.saturating_sub(1)),
                false => function.arity.to_string(),
            })
            .collect();
        counts.sort();
        counts.dedup();
        // A function declared in a body goes by the name it is written
        // with, preserving any `.Variant` or namespace prefix on constructors.
        let shown = if crate::lang::compiler::local_names::is_local_name(qualified_name)
            && !qualified_name.contains('.')
        {
            std::borrow::Cow::Borrowed(crate::lang::compiler::local_names::written_name(
                qualified_name,
            ))
        } else {
            crate::lang::compiler::local_names::strip_local_owner(qualified_name)
        };
        (!counts.is_empty()).then(|| {
            format!(
                "Function '{shown}' expects {} arguments, got {arity}",
                counts.join(" or ")
            )
        })
    }

    /// Execute the call-lib built-in function with lazy argument handling
    pub fn execute_call_lib_builtin(&mut self, args: &[Val]) -> VmResult<Val> {
        if args.len() != 2 {
            return Err(VmError::runtime_with_ip(
                format!(
                    "call-lib expects 2 arguments (function_ref, args), got {}",
                    args.len()
                ),
                self.instruction_pointer,
            ));
        }

        let function_ref_lazy = &args[0];
        let function_args_lazy = &args[1];

        // Debug: Check if we received lazy thunks
        // eprintln!("CALL-LIB DEBUG: Received lazy args");

        // Evaluate the function reference (first argument)
        let function_ref = if let Val::Box(boxed) = function_ref_lazy {
            if let Some(_lazy_thunk) = boxed
                .as_any()
                .downcast_ref::<crate::lang::bytecode::LambdaInfo>()
            {
                // eprintln!("CALL-LIB DEBUG: Evaluating function reference lazy thunk");
                match crate::lang::hot::core::do_eval(self, &[Val::Box(boxed.clone())]) {
                    crate::lang::hot::r#type::HotResult::Ok(val) => val,
                    crate::lang::hot::r#type::HotResult::Err(e) => {
                        return Err(VmError::runtime(format!(
                            "Failed to evaluate function reference: {:?}",
                            e
                        )));
                    }
                }
            } else {
                function_ref_lazy.clone()
            }
        } else {
            function_ref_lazy.clone()
        };

        // Extract function name from reference
        let function_name: String = match &function_ref {
            Val::Str(name) => (**name).to_owned(),
            Val::Box(boxed) => {
                // Check if this is a FunctionRef and extract the actual function name
                if let Some(function_ref) = boxed
                    .as_any()
                    .downcast_ref::<crate::lang::runtime::function_ref::FunctionRef>(
                ) {
                    tracing::trace!(
                        "VM: call-lib extracting function name from FunctionRef: {}",
                        function_ref.name
                    );
                    function_ref.name.clone()
                } else {
                    // Fallback to string representation
                    boxed.to_string()
                }
            }
            _ => {
                return Err(VmError::runtime(format!(
                    "call-lib: first argument must be a function reference, got {:?}",
                    function_ref
                )));
            }
        };

        // Handle both lazy and normal arguments intelligently
        // Processing call-lib arguments

        let args_vec = if let Val::Box(boxed) = function_args_lazy {
            if let Some(_lazy_thunk) = boxed
                .as_any()
                .downcast_ref::<crate::lang::bytecode::LambdaInfo>()
            {
                // Function args is a lazy thunk

                // DYNAMIC LAZY INSPECTION: Check if any arguments are actually lazy thunks
                // First, evaluate the args vector to inspect its contents
                let temp_evaluated_vec =
                    match crate::lang::hot::core::do_eval(self, &[Val::Box(boxed.clone())]) {
                        crate::lang::hot::r#type::HotResult::Ok(val) => val,
                        crate::lang::hot::r#type::HotResult::Err(e) => {
                            return Err(VmError::runtime(format!(
                                "Failed to evaluate args vector for inspection: {:?}",
                                e
                            )));
                        }
                    };

                let has_lazy_args = if let Val::Vec(ref vec) = temp_evaluated_vec {
                    vec.iter().any(|arg| {
                        if let Val::Box(arg_boxed) = arg {
                            arg_boxed
                                .as_any()
                                .downcast_ref::<crate::lang::bytecode::LambdaInfo>()
                                .is_some()
                        } else {
                            false
                        }
                    })
                } else {
                    false
                };

                tracing::trace!(
                    "call-lib: Function '{}' has lazy args: {}",
                    function_name,
                    has_lazy_args
                );

                if has_lazy_args {
                    // Target function expects lazy args - preserving lazy thunks
                    // eprintln!("CALL-LIB DEBUG: Target function '{}' expects lazy args - preserving lazy thunks", function_name);
                    // For functions that expect lazy arguments, evaluate the vector but preserve inner lazy thunks
                    let evaluated_vec =
                        match crate::lang::hot::core::do_eval(self, &[Val::Box(boxed.clone())]) {
                            crate::lang::hot::r#type::HotResult::Ok(val) => val,
                            crate::lang::hot::r#type::HotResult::Err(e) => {
                                return Err(VmError::runtime(format!(
                                    "Failed to evaluate args vector: {:?}",
                                    e
                                )));
                            }
                        };

                    match evaluated_vec {
                        Val::Vec(vec) => Arc::unwrap_or_clone(vec).into_inner(),
                        _ => {
                            return Err(VmError::runtime(format!(
                                "call-lib: second argument must evaluate to an array, got {:?}",
                                evaluated_vec
                            )));
                        }
                    }
                } else {
                    // Target function doesn't expect lazy args - evaluating all
                    // For regular functions, evaluate everything
                    // Evaluating args vector lazy thunk
                    let evaluated_vec =
                        match crate::lang::hot::core::do_eval(self, &[Val::Box(boxed.clone())]) {
                            crate::lang::hot::r#type::HotResult::Ok(val) => {
                                // Args vector lazy thunk evaluated successfully
                                val
                            }
                            crate::lang::hot::r#type::HotResult::Err(e) => {
                                // Args vector lazy thunk evaluation failed
                                return Err(VmError::runtime(format!(
                                    "Failed to evaluate args vector: {:?}",
                                    e
                                )));
                            }
                        };

                    match evaluated_vec {
                        Val::Vec(vec) => {
                            // Evaluate any lazy thunks within the vector
                            let mut evaluated_args = Vec::new();
                            for arg in Arc::unwrap_or_clone(vec) {
                                if let Val::Box(arg_boxed) = &arg {
                                    if arg_boxed
                                        .as_any()
                                        .downcast_ref::<crate::lang::bytecode::LambdaInfo>()
                                        .is_some()
                                    {
                                        tracing::trace!(
                                            "Evaluating lazy thunk argument: {:?}",
                                            arg
                                        );
                                        let evaluated_arg =
                                            match crate::lang::hot::core::do_eval(self, &[arg]) {
                                                crate::lang::hot::r#type::HotResult::Ok(val) => {
                                                    tracing::trace!(
                                                        "Lazy thunk evaluated to: {:?}",
                                                        val
                                                    );
                                                    val
                                                }
                                                crate::lang::hot::r#type::HotResult::Err(e) => {
                                                    tracing::trace!(
                                                        "Lazy thunk evaluation failed: {:?}",
                                                        e
                                                    );
                                                    return Err(VmError::runtime(format!(
                                                        "Failed to evaluate argument: {:?}",
                                                        e
                                                    )));
                                                }
                                            };
                                        evaluated_args.push(evaluated_arg);
                                    } else {
                                        evaluated_args.push(arg);
                                    }
                                } else {
                                    evaluated_args.push(arg);
                                }
                            }
                            evaluated_args
                        }
                        _ => {
                            return Err(VmError::runtime(format!(
                                "call-lib: second argument must evaluate to an array, got {:?}",
                                evaluated_vec
                            )));
                        }
                    }
                }
            } else {
                return Err(VmError::runtime(format!(
                    "call-lib: expected lazy thunk for args, got Box with other content: {:?}",
                    boxed
                )));
            }
        } else {
            // Handle normal arguments (Vec directly) - this is the new approach
            match function_args_lazy {
                Val::Vec(vec) => {
                    // Function args is a normal Vec

                    // DYNAMIC LAZY INSPECTION: Check if any arguments are actually lazy thunks
                    let has_lazy_args = vec.iter().any(|arg| {
                        if let Val::Box(arg_boxed) = arg {
                            arg_boxed
                                .as_any()
                                .downcast_ref::<crate::lang::bytecode::LambdaInfo>()
                                .is_some()
                        } else {
                            false
                        }
                    });

                    tracing::trace!(
                        "call-lib: Function '{}' (Vec args) has lazy args: {}",
                        function_name,
                        has_lazy_args
                    );

                    // Pass arguments as-is (lazy thunk creation is handled at compile time)
                    vec.to_vec()
                }
                _ => {
                    return Err(VmError::runtime(format!(
                        "call-lib: expected Vec or lazy thunk for args, got: {:?}",
                        function_args_lazy
                    )));
                }
            }
        };

        tracing::trace!(
            "VM: call-lib calling '{}' with {} args: {:?}",
            function_name,
            args_vec.len(),
            args_vec
        );

        // Strict-argument law: this is a compiled call boundary, so args get
        // the same preparation as ordinary calls (Result.Ok auto-unwraps,
        // Result.Err halts). Lazy thunks pass through untouched, which keeps
        // Result-aware natives with lazy params (is-err, if-err, ...) working.
        let args_vec = self.prepare_lib_call_args(&function_name, args_vec)?;

        // Call the hotlib function
        self.execute_call_lib_owned(&function_name, args_vec)
    }

    /// [`Self::execute_call_lib`] for a caller that owns `args`: a native
    /// with a by-value form (see `coll::owning_writer`) takes them, and
    /// writes its collection in place when nothing else holds it.
    pub(crate) fn execute_call_lib_owned(
        &mut self,
        function_name: &str,
        args: Vec<Val>,
    ) -> VmResult<Val> {
        if function_name == "::hot::coll/update-in" {
            let _native_scope = self.guard_native(function_name, &args)?;
            self.check_constraint_native(function_name)?;
            let given = [Val::Null, args.get(1).cloned().unwrap_or(Val::Null)];
            return match crate::lang::hot::coll::update_in_owned(self, args) {
                crate::lang::hot::r#type::HotResult::Ok(val) => {
                    self.check_update(function_name, &given, &[], val)
                }
                crate::lang::hot::r#type::HotResult::Err(err) => self.dispatch_hotlib_err(err),
            };
        }
        // It does no I/O of its own: the natives it and its function call are
        // guarded each.
        if function_name == "::hot::coll/update" {
            self.check_constraint_native(function_name)?;
            return self.update_key(args);
        }
        let Some(writer) = crate::lang::hot::coll::owning_writer(function_name, &args) else {
            return self.execute_call_lib(function_name, &args);
        };
        let _native_scope = self.guard_native(function_name, &args)?;
        // A `where` predicate may only call pure natives.
        self.check_constraint_native(function_name)?;
        let merge = function_name == "::hot::coll/merge";
        // A plain JSON map with a `$type` key is no typed value: only a
        // wrapper or a native record's qualified tag is (see `val::hot_tag`).
        let typed_target = matches!(
            args.first(),
            Some(Val::Map(entries)) if crate::val::hot_tag(entries).is_some()
        );
        if merge && !typed_target {
            // A plain Map's own fields declare no types, so a merge into one
            // can break only a typed value it deep-merges a Map into: one a
            // patch writes a Map over. A patch of plain values (`{k: n}`)
            // writes values that were checked when they were made. A program
            // with no typed values has nothing to check (as `check_merge`).
            let deep = !(self.program.constraint_types.is_empty()
                && self.program.type_meta.is_empty())
                && args.iter().skip(1).any(|patch| {
                    matches!(
                        crate::val::as_fields(patch),
                        Val::Map(fields) if fields.values().any(|value| matches!(value, Val::Map(_)))
                    )
                });
            if !deep {
                return match writer(args) {
                    crate::lang::hot::r#type::HotResult::Ok(val) => Ok(val),
                    crate::lang::hot::r#type::HotResult::Err(err) => self.dispatch_hotlib_err(err),
                };
            }
        }
        match function_name {
            // A merge's check follows what it merged in; the target itself
            // is given up for the write.
            "::hot::coll/merge" => {
                // The usual merge has one patch, held without a Vec.
                let (patch, patches) = match args.as_slice() {
                    [_, patch] => (Some(patch.clone()), Vec::new()),
                    _ => (None, args.iter().skip(1).cloned().collect()),
                };
                match writer(args) {
                    crate::lang::hot::r#type::HotResult::Ok(val) => match &patch {
                        Some(patch) => self.check_merge(val, std::slice::from_ref(patch)),
                        None => self.check_merge(val, &patches),
                    },
                    crate::lang::hot::r#type::HotResult::Err(err) => self.dispatch_hotlib_err(err),
                }
            }
            // Its check follows the path, which outlives the write.
            "::hot::coll/assoc-in" => {
                let given = [Val::Null, args.get(1).cloned().unwrap_or(Val::Null)];
                match writer(args) {
                    crate::lang::hot::r#type::HotResult::Ok(val) => {
                        self.check_update(function_name, &given, &[], val)
                    }
                    crate::lang::hot::r#type::HotResult::Err(err) => self.dispatch_hotlib_err(err),
                }
            }
            // An update keeps a typed value's type, so it must keep the
            // type's constraints too: the field it wrote, and its `where`.
            "::hot::coll/assoc" if typed_target => {
                let key = args.get(1).cloned().unwrap_or(Val::Null);
                match writer(args) {
                    crate::lang::hot::r#type::HotResult::Ok(val) => {
                        self.check_updated_record(val, std::slice::from_ref(&key))
                    }
                    crate::lang::hot::r#type::HotResult::Err(err) => self.dispatch_hotlib_err(err),
                }
            }
            _ => match writer(args) {
                crate::lang::hot::r#type::HotResult::Ok(val) => {
                    self.check_update(function_name, &[], &[], val)
                }
                crate::lang::hot::r#type::HotResult::Err(err) => self.dispatch_hotlib_err(err),
            },
        }
    }

    /// `update(map, key, func)`, which is `assoc(map, key, func(get(map, key)))`
    /// with the value taken out of the map for the call: `func` then writes it
    /// in place when nothing else holds it. The calls of `func` and `assoc`
    /// prepare their arguments as they do in that expression, so an `Err`
    /// halts, or reaches a `Result` parameter, as it would there.
    pub(crate) fn update_key(&mut self, args: Vec<Val>) -> VmResult<Val> {
        use crate::lang::hot::r#type::HotResult;
        const ASSOC: &str = "::hot::coll/assoc";
        let [map, key, func] = match <[Val; 3]>::try_from(args) {
            Ok(args) => args,
            Err(args) => {
                return self.dispatch_hotlib_err(Val::from(format!(
                    "::hot::coll/update expects 3 arguments (map, key, func), got {}",
                    args.len()
                )));
            }
        };
        let mut args = self.prepare_std_args("::hot::coll/get", vec![map, key])?;
        let current = match crate::lang::hot::coll::get(&args) {
            HotResult::Ok(current) => current,
            HotResult::Err(error) => return self.dispatch_hotlib_err(error),
        };
        // `assoc` writes over this null, or adds a key that isn't there.
        let (map, key) = args.split_at_mut(1);
        crate::val::with_fields_mut(&mut map[0], |fields| {
            if let Some(held) = fields.get_mut(&key[0]) {
                *held = Val::Null;
            }
        });

        let given = self.prepare_call_args(CallTarget::Value(&func), vec![current])?;
        // A lambda runs its compiled code when it has some.
        args.push(match self.try_jit_lambda_call_given(&func, given, None)? {
            Ok(value) => value,
            Err(given) => self.call_register_value(func, given)?,
        });
        let args = self.prepare_std_args(ASSOC, args)?;
        self.execute_call_lib_owned(ASSOC, args)
    }

    /// Prepare the arguments of a call of hot-std's function `name`, which
    /// hands them to the native of that name: for the one, then the other.
    fn prepare_std_args(&mut self, name: &str, args: Vec<Val>) -> VmResult<Vec<Val>> {
        // Any other value reaches the native as it is.
        if !args.iter().any(Self::is_result_shaped) && !self.meta_calls_read.load(Ordering::Relaxed)
        {
            return Ok(args);
        }
        self.ready_to_look_up(name);
        let target = self
            .find_best_function_overload(name, &args)
            .map_or(CallTarget::Native(name), CallTarget::Function);
        let args = self.prepare_call_args(target, args)?;
        self.prepare_lib_call_args(name, args)
    }

    /// Prepare arguments crossing a compiled hotlib call boundary: strict
    /// Result values auto-unwrap `Ok` and halt on `Err`, exactly like
    /// ordinary call arguments (`unwrap_result_if_ok`). Lazy thunks pass
    /// through untouched, and the Result-aware inspection natives are
    /// exempt entirely — their parameters take Result values by contract,
    /// and they can receive raw (non-thunk) Errs when Rust-side HOF loops
    /// invoke their hot-std wrappers with Err elements. Rust-side internals
    /// that call `execute_call_lib` directly also bypass this preparation.
    pub(crate) fn prepare_lib_call_args(
        &mut self,
        function_name: &str,
        mut args: Vec<Val>,
    ) -> VmResult<Vec<Val>> {
        if Self::is_result_aware_native(function_name) {
            return Ok(args);
        }
        for arg in args.iter_mut() {
            // Fast path: only Result-shaped values need preparation; leave
            // everything else (including thunks) untouched without cloning.
            if Self::is_result_shaped(arg) {
                *arg = self.unwrap_result_if_ok(arg)?;
            }
        }
        Ok(args)
    }

    /// The natives whose hot-std signatures declare `Result` parameters,
    /// and so receive a Result as it is: the Result inspectors, `is-type`,
    /// `tap`, and the truthiness natives (an Err is falsy). `in` and `update`
    /// leave a Result to the functions they stand for.
    fn is_result_aware_native(function_name: &str) -> bool {
        let name = ["::hot::type/", "::hot::bool/", "::hot::io/"]
            .iter()
            .find_map(|prefix| function_name.strip_prefix(prefix))
            .unwrap_or(function_name);
        matches!(
            name,
            "is-ok"
                | "is-err"
                | "if-ok"
                | "if-err"
                | "is-result"
                | "ok-value"
                | "err-value"
                | "is-type"
                | "tap"
                | "is-truthy"
                | "not"
                | "or"
                | "and"
                | "::hot::cmp/in"
                | "::hot::coll/update"
        )
    }

    pub(crate) fn is_result_shaped(val: &Val) -> bool {
        // The tag is read once; only an Ok or Err tag has its shape checked.
        matches!(val, Val::Map(map)
            if matches!(
                crate::val::tagged_type_name(map),
                Some("::hot::type/Result.Err" | "::hot::type/Result.Ok")
            ) && crate::val::is_tagged_wrapper(map))
    }

    /// Look up core function name by unqualified name
    /// Core functions are determined solely by having "core" metadata and being registered in core_functions
    pub fn lookup_core_function_name(&self, name: &str) -> Option<String> {
        tracing::trace!(
            "VM: Searching for core function '{}' in core functions registry ({} entries)",
            name,
            self.core_functions.len()
        );

        if let Some(known) = self.core_name_memo.borrow().get(name) {
            return known.clone();
        }
        let found = core_function_name(&self.core_functions, name).map(str::to_string);
        memoize(&self.core_name_memo, name, found.clone());
        if let Some(core_name) = found {
            tracing::trace!("VM: Found core function '{}' -> '{}'", name, core_name);
            return Some(core_name);
        }

        tracing::trace!(
            "VM: Core function '{}' not found in core functions registry or hotlib",
            name
        );

        // If the registry is empty, that's the problem
        if self.core_functions.is_empty() {
            tracing::error!(
                "VM: Core functions registry is empty! This indicates a compilation issue."
            );
        }

        None
    }

    /// Call a hotlib function
    pub(crate) fn call_hotlib_function(
        &mut self,
        function_name: &str,
        args: &[Val],
    ) -> VmResult<Val> {
        let _native_scope = self.guard_native(function_name, args)?;
        tracing::trace!(
            "VM: Calling hotlib function '{}' with {} args",
            function_name,
            args.len()
        );
        // A `where` predicate may only call pure natives.
        self.check_constraint_native(function_name)?;

        // Get the hotlib map
        let hotlib_map = crate::lang::hot::get_hotlib_map();

        // Try to find and call the function using enum-based dispatch
        if let Some(lib_fn) = hotlib_map.get(function_name) {
            tracing::trace!(
                "VM: Found hotlib function '{}', calling with {} args: {:?}",
                function_name,
                args.len(),
                args
            );
            let result = match lib_fn {
                crate::lang::hot::HotLibFn::LibFn(func) => {
                    // Regular function - call directly
                    tracing::trace!("VM: Calling regular hotlib function '{}'", function_name);
                    func(args)
                }
                crate::lang::hot::HotLibFn::VmAwareFn(func)
                | crate::lang::hot::HotLibFn::VmAwareJitFn(func, _) => {
                    // VM-aware function - pass mutable reference to VM
                    func(self, args)
                }
            };

            match result {
                crate::lang::hot::r#type::HotResult::Ok(val) => {
                    tracing::trace!(
                        "VM: Hotlib function '{}' returned: {:?}",
                        function_name,
                        val
                    );
                    Ok(val)
                }
                crate::lang::hot::r#type::HotResult::Err(err) => {
                    tracing::trace!("VM: Hotlib function '{}' failed: {:?}", function_name, err);
                    // A native's failure is an Err value, as through `call-lib`.
                    self.dispatch_hotlib_err(err)
                }
            }
        } else {
            tracing::trace!(
                "VM: Unknown hotlib function '{}', returning null",
                function_name
            );
            Ok(Val::Null)
        }
    }

    /// Execute a lambda
    pub fn execute_lambda(&mut self, lambda_val: &Val, args: &[Val]) -> VmResult<Val> {
        self.execute_lambda_args(lambda_val, CallArgs::Lent(args))
    }

    /// Run a lambda whose function has more than one signature, a variadic
    /// one, or a body that calls itself in tail position
    /// (`LambdaInfo::overloads`). The call goes to the
    /// signature a call of a function of that name reaches, chosen and
    /// checked as for any function. The signatures read their captures, and
    /// the frames the lambda was created in, through a frame holding its
    /// closure, as each lambda's own frame does.
    fn execute_overloaded_lambda(
        &mut self,
        lambda: &crate::lang::bytecode::LambdaInfo,
        name: &str,
        args: CallArgs<'_>,
    ) -> VmResult<Val> {
        let functions = self.program.functions.len();
        if self.local_dispatch.0 != functions {
            self.local_dispatch = (functions, AHashMap::new());
        }
        let (held_name, sole) = match self.local_dispatch.1.get(name) {
            Some((held, sole)) => (Arc::clone(held), *sole),
            None => {
                let held: Arc<str> = Arc::from(name);
                self.local_dispatch
                    .1
                    .insert(name.to_string(), (Arc::clone(&held), None));
                (held, None)
            }
        };
        let mut scope = LexicalScope::new(ScopeType::Function, Some(self.scope_stack.len()));
        scope.link = lambda.defining_frame;
        scope.closure_of = Some(held_name);
        scope.family = lambda.family.clone();
        let definer = lambda
            .defining_frame
            .and_then(|link| self.live_link_target(link));
        for var_name in &lambda.code().capture_vars {
            if let Some(value) = lambda.closure_env.get(var_name) {
                scope.variables.insert(var_name.clone(), value.clone());
            } else if let Some(value) =
                definer.and_then(|target| self.lookup_in_definer_call(target, var_name))
            {
                scope.variables.insert(var_name.clone(), value);
            }
        }
        let args = match args {
            CallArgs::Lent(args) => args.to_vec(),
            CallArgs::Given(args) => args,
        };
        let depth = self.scope_stack.len();
        self.scope_stack.push(scope);
        let result = match sole {
            Some((function_id, arity)) if arity == args.len() => {
                self.execute_compiled_user_function_given(function_id, args)
            }
            _ => match self.find_best_function_overload(name, &args) {
                Some(function_id) => match self.overload_for_args(function_id, &args) {
                    Ok(fitting) => {
                        if fitting.is_none()
                            && self.is_sole_signature(function_id, args.len())
                            && let Some(entry) = self.local_dispatch.1.get_mut(name)
                        {
                            entry.1 = Some((function_id, args.len()));
                        }
                        self.execute_compiled_user_function_given(
                            fitting.unwrap_or(function_id),
                            args,
                        )
                    }
                    Err(error) => Err(error),
                },
                // No signature takes these arguments: the call by name says so.
                None => self.call_function_val(&Val::from(name), args),
            },
        };
        self.scope_stack.truncate(depth);
        result
    }

    /// Whether a call with `args` of `lambda`, the closure over the function
    /// `name` declared in a body, can run the closure's own code, as a
    /// lambda's runs: the function takes exactly these arguments as they are
    /// (see `BytecodeProgram::direct_locals`). Any other call goes to the
    /// function registered under the name, for what a call of a function
    /// does with its arguments.
    #[inline]
    fn runs_direct(
        &self,
        lambda: &crate::lang::bytecode::LambdaInfo,
        name: &str,
        args: &[Val],
    ) -> bool {
        let params = lambda.direct_params.get_or_init(|| {
            self.program.direct_locals.get(name).and_then(|types| {
                types
                    .iter()
                    .map(|declared| crate::lang::bytecode::DirectParam::from_declared(declared))
                    .collect()
            })
        });
        params.as_deref().is_some_and(|params| {
            params.len() == args.len()
                && params
                    .iter()
                    .zip(args)
                    .all(|(param, arg)| param.matches(arg))
        })
    }

    /// Whether `function_id` is the one signature its name has for `count`
    /// arguments, whatever their types.
    fn is_sole_signature(&mut self, function_id: FunctionId, count: usize) -> bool {
        let fixed = self
            .program
            .functions
            .get(function_id as usize)
            .is_some_and(|info| !info.is_variadic && info.arity as usize == count);
        fixed && self.overload_set(function_id).is_none()
    }

    /// Where the frame of a call to `function_id`, a function declared in a
    /// body, continues its name lookups: the scope that holds its closure's
    /// captures. A call through the closure has it right below; a call from
    /// the function's own body has it as its own frame's link. Without it
    /// the frame would read a captured name from its caller's frames, where
    /// a parameter or a later binding of the name stands in for it.
    fn closure_scope_link(
        &self,
        function_id: FunctionId,
    ) -> Option<crate::lang::bytecode::FrameLink> {
        let name = self
            .program
            .functions
            .get(function_id as usize)?
            .name
            .as_str();
        let holds_captures =
            |index: usize| self.scope_stack[index].closure_of.as_deref() == Some(name);
        let link = |index: usize| crate::lang::bytecode::FrameLink {
            scope: (index, self.scope_stack[index].frame_id),
            boundary: None,
        };
        let top = self.scope_stack.len().checked_sub(1)?;
        if holds_captures(top) {
            return Some(link(top));
        }
        let caller = self.scope_stack.iter().rposition(|scope| scope.call)?;
        let target = self.live_link_target(self.scope_stack[caller].link?)?;
        holds_captures(target).then(|| link(target))
    }

    /// Run a lambda on arguments its caller lends or gives up; a given
    /// argument is bound to its parameter by moving it.
    pub(crate) fn execute_lambda_args(
        &mut self,
        lambda_val: &Val,
        mut args: CallArgs<'_>,
    ) -> VmResult<Val> {
        self.poll_execution_cancelled()?;
        self.ready_to_run_closure();
        // Lambda self-recursion (CallLambda -> execute_lambda -> ...) never
        // passes through execute_user_function's depth guard, so the stack
        // backstop must be checked here as well.
        if crate::lang::runtime::limits::vm_stack_exhausted() {
            return Err(VmError::runtime(
                crate::lang::runtime::limits::stack_budget_exhausted_message(),
            ));
        }
        super::jit::increment_lambda_interpreter_call_count();

        // Extract lambda information from the value - use Cow pattern to avoid clone when possible
        let lambda_info_ref = match lambda_val {
            Val::Box(boxed_val) => {
                // Try to downcast to LambdaInfo
                if let Some(lambda_info) = boxed_val
                    .as_any()
                    .downcast_ref::<crate::lang::bytecode::LambdaInfo>()
                {
                    lambda_info
                } else {
                    return Err(VmError::runtime(
                        "Lambda value does not contain LambdaInfo".to_string(),
                    ));
                }
            }
            _ => {
                return Err(VmError::runtime(format!(
                    "Invalid lambda value type: {:?}",
                    lambda_val
                )));
            }
        };

        if let Some(name) = &lambda_info_ref.overloads
            && !self.runs_direct(lambda_info_ref, name, args.as_slice())
        {
            return self.execute_overloaded_lambda(lambda_info_ref, name, args);
        }

        tracing::trace!(
            "VM: Executing lambda with {} parameters, {} args, {} captured vars, is_lazy_param: {}",
            lambda_info_ref.parameters.len(),
            args.as_slice().len(),
            lambda_info_ref.capture_vars.len(),
            lambda_info_ref.is_lazy_param
        );

        // Relaxed parameter count handling: bind up to min length; extra args ignored, missing args as Null
        if args.as_slice().len() != lambda_info_ref.parameters.len() {
            tracing::trace!(
                "VM: Lambda parameter count mismatch (expected {}, got {}), proceeding with relaxed binding",
                lambda_info_ref.parameters.len(),
                args.as_slice().len()
            );
        }

        let already_captured = lambda_info_ref.closure_env.len()
            >= lambda_info_ref.capture_vars.len()
            || lambda_info_ref
                .capture_vars
                .iter()
                .all(|name| lambda_info_ref.closure_env.contains_key(name));

        // Use Cow pattern: only clone if we need to mutate closure_env
        let lambda_info: std::borrow::Cow<'_, crate::lang::bytecode::LambdaInfo> =
            if already_captured {
                // Fast path: use reference, no clone needed
                tracing::trace!(
                    "VM: Using {} pre-captured closure variables (no clone)",
                    lambda_info_ref.closure_env.len()
                );
                std::borrow::Cow::Borrowed(lambda_info_ref)
            } else {
                // A name that nothing binds yet (a type of the lambda's own
                // namespace, called by its id) stays missing on every call, so
                // the lambda is copied only for one that something does.
                let mut found: Vec<(&String, Val)> = Vec::new();

                // Fill the captures that creation couldn't resolve, such as a
                // local function that calls one defined after it. Those
                // bindings sit in the definer's frames while its call is live.
                // Once they are gone (a lambda returned from its definer, or
                // one compiled code created), the name means what it means in
                // the lambda's namespace: no other call's frame is searched.
                for var_name in &lambda_info_ref.capture_vars {
                    if lambda_info_ref.closure_env.contains_key(var_name) {
                        continue;
                    }
                    let definer = lambda_info_ref
                        .defining_frame
                        .map(|link| self.live_link_target(link));
                    let from_definer = definer
                        .flatten()
                        .and_then(|target| self.lookup_in_definer_call(target, var_name));
                    if let Some(var_value) = from_definer {
                        tracing::trace!(
                            "VM: Captured variable '{}' from lexical scope = {:?}",
                            var_name,
                            var_value
                        );
                        found.push((var_name, var_value));
                        continue;
                    }
                    // A function or type declared in a body after the lambda
                    // was made: its maker's record of declarations has it.
                    // Without one, the name is left to the read of it (see
                    // `load_variable`); only a lambda still inside its
                    // maker's call takes the stand-ins below.
                    if crate::lang::compiler::local_names::is_local_name(var_name) {
                        if let Some(declared) = Self::declared_for(lambda_info_ref, var_name) {
                            found.push((var_name, declared));
                            continue;
                        }
                        if definer == Some(None) {
                            continue;
                        }
                    }
                    // The lambda's namespace and core. The frames on the stack
                    // now are its caller's, which it doesn't see. (Code with no
                    // namespace declaration runs in the current one.)
                    let namespace = if lambda_info_ref.defining_namespace.is_empty() {
                        self.current_namespace.as_str()
                    } else {
                        lambda_info_ref.defining_namespace.as_str()
                    };
                    if let Some(var_value) = self.lookup_outside_calls(namespace, var_name) {
                        tracing::trace!(
                            "VM: Captured variable '{}' from its namespace = {:?}",
                            var_name,
                            var_value
                        );
                        found.push((var_name, var_value));
                        continue;
                    }

                    // Check if it's a core function - capture as function reference
                    if let Some(core_fn_name) = self.lookup_core_function_name(var_name) {
                        let fn_ref = crate::lang::runtime::function_ref::FunctionRef::new(
                            core_fn_name.clone(),
                        );
                        found.push((var_name, Val::Box(Box::new(fn_ref))));
                        tracing::trace!(
                            "VM: Captured '{}' as core function reference '{}' at lambda execution",
                            var_name,
                            core_fn_name
                        );
                        continue;
                    }

                    // Check if it's any other user function
                    if let Some(function_id) = self.find_best_function_overload(var_name, &[])
                        && let Some(fn_info) = self.program.functions.get(function_id as usize)
                    {
                        let qualified_name = format!("{}/{}", fn_info.namespace, fn_info.name);
                        let fn_ref = crate::lang::runtime::function_ref::FunctionRef::new(
                            qualified_name.clone(),
                        );
                        found.push((var_name, Val::Box(Box::new(fn_ref))));
                        tracing::trace!(
                            "VM: Captured '{}' as function reference '{}' at lambda execution",
                            var_name,
                            qualified_name
                        );
                        continue;
                    }

                    // No fallback - if variable is not found in lexical scope or current namespace,
                    // it should be resolved during lambda execution using proper scoping rules
                    tracing::trace!(
                        "VM: Variable '{}' not found in lexical scope or current namespace - will resolve during lambda execution",
                        var_name
                    );
                }
                if found.is_empty() {
                    std::borrow::Cow::Borrowed(lambda_info_ref)
                } else {
                    let mut lambda_info_owned = lambda_info_ref.clone();
                    for (name, value) in found {
                        lambda_info_owned.closure_env.insert(name.clone(), value);
                    }
                    std::borrow::Cow::Owned(lambda_info_owned)
                }
            };

        // Create a new lexical scope for lambda execution. Its lookups
        // continue in the frames the lambda was created in.
        let mut lambda_scope = LexicalScope::new(ScopeType::Function, Some(self.scope_stack.len()));
        lambda_scope.link = lambda_info.defining_frame;
        lambda_scope.family = lambda_info.family.clone();
        lambda_scope
            .variables
            .reserve(lambda_info.closure_env.len() + lambda_info.parameters.len());

        // Bind captured variables to closure environment FIRST
        // (so parameters can shadow them if names conflict)
        for (var_name, var_value) in &lambda_info.closure_env {
            tracing::trace!(
                "VM: Binding captured variable '{}' to {:?}",
                var_name,
                var_value
            );
            lambda_scope
                .variables
                .insert(var_name.clone(), var_value.clone());
        }

        // Bind lambda parameters to arguments SECOND
        // (parameters take precedence over captured variables with the same name)
        for (i, param_name) in lambda_info.parameters.iter().enumerate() {
            let arg_value = args.bind(i);
            tracing::trace!("VM: Binding lambda parameter '{}' to value", param_name);
            lambda_scope.variables.insert(param_name.clone(), arg_value);
        }

        // Push the lambda scope onto the scope stack
        let saved_scope_depth = self.scope_stack.len();
        let saved_flow_context_depth = self.flow_contexts.len();
        // The lambda's bindings are its own, never a binding of a flow
        // the caller has open.
        let saved_flow_frame_base =
            std::mem::replace(&mut self.flow_frame_base, saved_flow_context_depth);
        let saved_skip_flag = self.skip_until_branch_end;
        let saved_skip_cond_flow = self.skip_remaining_cond_flow;
        self.scope_stack.push(lambda_scope);

        // Switch to the lambda's defining namespace when it differs from the
        // caller's; same-namespace calls have nothing to switch or restore.
        let saved_namespace = if self.current_namespace != lambda_info.defining_namespace {
            let prev = std::mem::replace(
                &mut self.current_namespace,
                lambda_info.defining_namespace.clone(),
            );
            tracing::trace!(
                "VM: Switched namespace from '{}' to '{}' for lambda execution",
                prev,
                self.current_namespace
            );
            Some(prev)
        } else {
            None
        };

        // Save current instruction pointer and push a disjoint register frame
        // for the lambda body so nested/recursive calls never clobber caller registers.
        let saved_instruction_pointer = self.instruction_pointer;
        let saved_register_base = self.register_base;
        let saved_register_count = self.registers.len();
        self.register_base = saved_register_count;
        self.ensure_register_capacity(saved_register_count + lambda_info.register_count as usize);

        // Execute lambda instructions with proper instruction pointer management
        let mut lambda_ip = 0;
        let mut last_result = Val::Null;

        // The body runs in a closure so that an error still restores the
        // caller's registers, scope and namespace below.
        let body = (|| -> VmResult<()> {
            // What each instruction may move (see `lang::moves`); none when
            // the lambda carries no plan for these instructions.
            let plan: &[u8] = if lambda_info.moves.len() == lambda_info.instructions.len() {
                &lambda_info.moves
            } else {
                &[]
            };
            while lambda_ip < lambda_info.instructions.len() {
                self.poll_execution_cancelled()?;
                let instruction = &lambda_info.instructions[lambda_ip];
                let moves = plan.get(lambda_ip).copied().unwrap_or(0);
                // A `where` predicate draws each instruction from its budget.
                self.charge_constraint_fuel()?;

                tracing::trace!("VM: Lambda instruction {}: {:?}", lambda_ip, instruction);

                // Respect branch skipping inside lambdas as well
                if let Some((ref skip_branch, skip_depth)) = self.skip_until_branch_end {
                    let current_depth = self.flow_contexts.len();
                    // Only apply skip if we're at the same flow depth
                    if current_depth == skip_depth {
                        // Only let the matching CondBranchEnd pass through to clear the skip
                        if let Instruction::CondBranchEnd { branch_name, .. } = instruction {
                            if branch_name == skip_branch {
                                // Execute via the main instruction machinery to clear the skip flag
                                let saved_main_ip = self.instruction_pointer;
                                self.instruction_pointer = lambda_ip;
                                self.execute_instruction(instruction, 0)?;
                                self.instruction_pointer = saved_main_ip;

                                // Track result for value-producing instructions
                                if let Some(dest) = self.get_instruction_dest(instruction)
                                    && let Ok(val) = self.get_register(dest)
                                {
                                    last_result = val.clone();
                                }

                                lambda_ip += 1;
                                continue;
                            } else {
                                // Skip all instructions until the matching CondBranchEnd
                                lambda_ip += 1;
                                continue;
                            }
                        } else {
                            // Skip non-CondBranchEnd instructions while waiting to reach the end of the branch
                            lambda_ip += 1;
                            continue;
                        }
                    }
                    // If at different depth, don't skip - let nested flows execute normally
                }

                // Skip remaining cond/match branches (conditions + bodies) until EndFlow
                if let Some(nested_depth) = self.skip_remaining_cond_flow {
                    match instruction {
                        Instruction::BeginFlow { .. } => {
                            self.skip_remaining_cond_flow = Some(nested_depth + 1);
                            lambda_ip += 1;
                            continue;
                        }
                        Instruction::EndFlow { .. } => {
                            if nested_depth > 0 {
                                self.skip_remaining_cond_flow = Some(nested_depth - 1);
                                lambda_ip += 1;
                                continue;
                            } else {
                                // Target EndFlow - stop skipping, fall through to execute
                                self.skip_remaining_cond_flow = None;
                            }
                        }
                        _ => {
                            lambda_ip += 1;
                            continue;
                        }
                    }
                }

                // Execute instruction directly without interfering with main VM instruction pointer
                match instruction {
                    // In a parallel flow, the main loop's LoadConst takes the
                    // flow's dependency levels and defers its thunks' captures.
                    Instruction::LoadConst { dest, constant } if !self.in_parallel_flow() => {
                        let constant_val = self.load_constant(*constant)?;

                        // If this is a lambda value, capture closure variables NOW (at creation time)
                        let constant_val = if let Val::Box(ref boxed) = constant_val {
                            if let Some(inner_lambda_info) = boxed
                                .as_any()
                                .downcast_ref::<crate::lang::bytecode::LambdaInfo>(
                            ) {
                                let mut captured_lambda = inner_lambda_info.clone();
                                captured_lambda.closure_env.clear();
                                captured_lambda.defining_frame = self.current_frame_link();

                                for var_name in &captured_lambda.code().capture_vars {
                                    if let Ok(var_value) = self.lookup_variable(var_name) {
                                        captured_lambda
                                            .closure_env
                                            .insert(var_name.clone(), var_value);
                                        tracing::trace!(
                                            "VM: Captured '{}' at inner lambda creation time",
                                            var_name
                                        );
                                    } else if let Ok(var_value) =
                                        self.unified_variable_lookup(var_name)
                                    {
                                        captured_lambda
                                            .closure_env
                                            .insert(var_name.clone(), var_value);
                                        tracing::trace!(
                                            "VM: Captured '{}' at inner lambda creation time (unified)",
                                            var_name
                                        );
                                    } else if let Some(own_closure) = self.running_closure(var_name)
                                    {
                                        // See the main loop's capture.
                                        captured_lambda
                                            .closure_env
                                            .insert(var_name.clone(), own_closure);
                                    } else if let Some(core_fn_name) =
                                        self.lookup_core_function_name(var_name)
                                    {
                                        // If it's a core function, capture as a function reference
                                        let fn_ref =
                                            crate::lang::runtime::function_ref::FunctionRef::new(
                                                core_fn_name.clone(),
                                            );
                                        captured_lambda
                                            .closure_env
                                            .insert(var_name.clone(), Val::Box(Box::new(fn_ref)));
                                        tracing::trace!(
                                            "VM: Captured '{}' as core function reference '{}' at inner lambda creation",
                                            var_name,
                                            core_fn_name
                                        );
                                    } else if let Some(function_id) =
                                        self.find_best_function_overload(var_name, &[])
                                        && !self.program.local_functions.contains(&function_id)
                                    {
                                        // If it's any other non-local user function, capture as a function reference
                                        if let Some(fn_info) =
                                            self.program.functions.get(function_id as usize)
                                        {
                                            let qualified_name = if fn_info.name.starts_with("::") {
                                                fn_info.name.clone()
                                            } else {
                                                format!("{}/{}", fn_info.namespace, fn_info.name)
                                            };
                                            let fn_ref =
                                                crate::lang::runtime::function_ref::FunctionRef::new(
                                                    qualified_name.clone(),
                                                );
                                            captured_lambda.closure_env.insert(
                                                var_name.clone(),
                                                Val::Box(Box::new(fn_ref)),
                                            );
                                            tracing::trace!(
                                                "VM: Captured '{}' as function reference '{}' at inner lambda creation",
                                                var_name,
                                                qualified_name
                                            );
                                        }
                                    }
                                }

                                self.join_family(&mut captured_lambda);
                                Val::Box(Box::new(captured_lambda))
                            } else {
                                constant_val
                            }
                        } else {
                            constant_val
                        };

                        self.set_register(*dest, constant_val)?;
                        last_result = self.get_register(*dest)?.clone();
                    }
                    Instruction::Move { dest, src } => {
                        let dead = moves & flag::FIRST != 0;
                        let value = self.consume_register(*src, dead)?;
                        self.set_register(*dest, value)?;
                        last_result = self.get_register(*dest)?.clone();
                    }
                    Instruction::LoadVar { dest, var_name } => {
                        let name = self.get_constant_string(*var_name)?;
                        let value = if moves & (flag::VAR | flag::REBOUND | flag::FIELD) != 0 {
                            self.take_variable(&name, moves)?
                        } else {
                            self.load_variable(&name)?
                        };
                        self.set_register(*dest, value)?;
                        last_result = self.get_register(*dest)?.clone();
                    }
                    Instruction::Call {
                        dest,
                        function,
                        args_start,
                        args_count,
                    } => {
                        // Mirror the main interpreter loop's Call handler:
                        // arguments are prepared for the callee's parameters
                        // (Ok unwraps, Err escalates with its payload message,
                        // unless the parameter is lazy or declared `Result`).
                        // As below: the call's result replaces this one.
                        last_result = Val::Null;
                        let args =
                            self.consume_registers(*args_start, *args_count as usize, moves)?;
                        let args = self.prepare_args_for_register(*function as RegisterId, args)?;
                        let result = self.execute_function_call(*function, args)?;
                        self.set_register(*dest, result)?;
                        last_result = self.get_register(*dest)?.clone();
                    }
                    Instruction::Return { value } => {
                        let dead = moves & flag::FIRST != 0;
                        last_result = self.consume_register(*value, dead)?;
                        break; // Exit lambda execution
                    }
                    // An Err (such as a failed `where` check on a parameter)
                    // returns from the lambda at once.
                    Instruction::CheckParam {
                        var_name,
                        spec,
                        mask,
                        each,
                    } => {
                        if let Some(error) =
                            self.execute_check_param(*var_name, *spec, *mask, *each)?
                        {
                            last_result = error;
                            break;
                        }
                    }
                    Instruction::ReturnIfErr { src } => {
                        let value = self.get_register(*src)?;
                        if value.is_err() {
                            last_result = value.clone();
                            break;
                        }
                    }
                    _ => {
                        // A call replaces `last_result` with its own when
                        // it returns. Until then the previous one may hold
                        // the collection the call receives, and a writer
                        // copies a collection something else holds.
                        if writes_part(instruction)
                            || matches!(
                                instruction,
                                Instruction::CallLambda { .. }
                                    | Instruction::CallWithSpread { .. }
                                    | Instruction::CallNative { .. }
                                    | Instruction::CallUserFunction { .. }
                                    | Instruction::CallLibBuiltin { .. }
                            )
                        {
                            last_result = Val::Null;
                        }
                        // For other instructions, we need to temporarily set the main IP
                        // and restore it after execution
                        let saved_main_ip = self.instruction_pointer;
                        self.instruction_pointer = lambda_ip;
                        self.execute_instruction(instruction, moves)?;
                        self.instruction_pointer = saved_main_ip;
                        self.release_operands(instruction, moves);

                        // Track result for value-producing instructions
                        if let Some(dest) = self.get_instruction_dest(instruction)
                            && let Ok(val) = self.get_register(dest)
                        {
                            last_result = val.clone();
                        }
                    }
                }

                lambda_ip += 1;
            }
            Ok(())
        })();

        // Restore instruction pointer and pop the lambda's register frame.
        self.instruction_pointer = saved_instruction_pointer;
        self.flow_frame_base = saved_flow_frame_base;
        self.registers.truncate(saved_register_count);
        self.register_base = saved_register_base;

        // Pop the lambda scope. An error also leaves the scopes and flow
        // contexts the body opened, so drop those too.
        if body.is_err() {
            self.scope_stack.truncate(saved_scope_depth);
            self.flow_contexts.truncate(saved_flow_context_depth);
            self.skip_until_branch_end = saved_skip_flag;
            self.skip_remaining_cond_flow = saved_skip_cond_flow;
        } else {
            self.scope_stack.truncate(saved_scope_depth);
        }

        // Restore original namespace if switched
        if let Some(saved_namespace) = saved_namespace {
            self.current_namespace = saved_namespace;
            tracing::trace!(
                "VM: Restored namespace to '{}' after lambda execution",
                self.current_namespace
            );
        }
        body?;
        self.check_moved_read()?;

        tracing::trace!(
            "VM: Lambda execution completed with result: {:?}",
            last_result
        );
        Ok(last_result)
    }

    /// Run the compiled code for calling `function_id` with `args`: `None`
    /// when there is none, or the thread is too deep in its stack to start
    /// it, for the interpreter to run the call. A traced call is traced as an
    /// interpreted one is.
    /// Run the call by `function_id`'s compiled code, if it has some for
    /// these arguments. Arguments the caller gave up (`CallArgs::Given`) go
    /// to the code as they are, and are spent when it runs; otherwise they
    /// are left for the interpreter.
    fn try_jit_call(
        &mut self,
        function_id: u32,
        args: &mut CallArgs<'_>,
    ) -> Result<Option<Val>, String> {
        self.poll_execution_cancelled()
            .map_err(|error| error.to_string())?;
        // First, as it can change which code suits this VM.
        let tracing = self.call_tracing();
        if self.jit.has_shared_candidates(function_id) {
            self.adopt_shared_code(function_id);
        }
        let Some(compiled) = self.jit.compiled_function(function_id, args.as_slice()) else {
            return Ok(None);
        };
        if !crate::lang::runtime::jit::can_start_compiled_code() {
            return Ok(None);
        }
        let call_id = if tracing != CallTracing::Off {
            self.begin_traced_call(function_id, args.as_slice())
        } else {
            None
        };
        let result = match std::mem::replace(args, CallArgs::Lent(&[])) {
            CallArgs::Given(given) => self.run_compiled_call_owned(function_id, &compiled, given),
            lent => {
                *args = lent;
                self.run_compiled_call(function_id, &compiled, args.as_slice())
            }
        };
        if let Ok(value) = &result
            && call_id.is_some()
            && !self.has_failed()
            && !self.has_cancelled()
        {
            self.end_traced_call(call_id, value);
        }
        result.map(Some)
    }

    /// Take the code other VMs running this program compiled for
    /// `function_id`, where it suits this VM (see `JitRuntimeState::adopt_shared`).
    #[cold]
    fn adopt_shared_code(&mut self, function_id: u32) {
        let shadows = self.native_core_shadows();
        let param_arrows = self.param_arrows(function_id);
        let tracing = self.call_tracing();
        self.jit.adopt_shared(
            function_id,
            CallNames::new(&self.namespace_variables, &self.core_functions, &shadows)
                .tracing(tracing)
                .param_arrows(&param_arrows),
        );
    }

    /// Enter a compiled call of `function_id`: its namespace, and its frame,
    /// as an interpreted call has.
    fn push_compiled_frame(&mut self, function_id: u32, args: Vec<Val>) -> VmResult<()> {
        let program = Arc::clone(&self.program);
        let Some(function) = program.functions.get(function_id as usize) else {
            return Ok(());
        };
        self.ensure_namespace_has_ns_variable(&function.namespace)?;
        self.current_namespace.clone_from(&function.namespace);
        let is_boundary = !program.local_functions.contains(&function_id);
        let mut frame = LexicalScope::compiled_frame(
            CompiledBindings {
                params: ParamNames::Function(program, function_id),
                args,
                captured: Default::default(),
            },
            is_boundary,
        );
        frame.function = Some(function_id);
        if !is_boundary {
            frame.link = self.closure_scope_link(function_id);
        }
        self.scope_stack.push(frame);
        Ok(())
    }

    /// Run `compiled`, the code for calling `function_id` with `args`.
    fn run_compiled_call(
        &mut self,
        function_id: u32,
        compiled: &crate::lang::runtime::jit::JitCompiledFunction,
        args: &[Val],
    ) -> Result<Val, String> {
        // Code that never looks up a name or runs other Hot code needs
        // neither the call's frame nor its namespace.
        if !compiled.needs_vm_scope() {
            let _jit_guard =
                crate::lang::runtime::jit::enter_jit_vm_ptr(self as *mut VirtualMachine);
            return compiled.call(args);
        }
        let saved_namespace = self.current_namespace.clone();
        let saved_scope_depth = self.scope_stack.len();
        self.push_compiled_frame(function_id, args.to_vec())
            .map_err(|err| err.to_string())?;

        let result = {
            let _jit_guard =
                crate::lang::runtime::jit::enter_jit_vm_ptr(self as *mut VirtualMachine);
            compiled.call(args)
        };
        self.scope_stack.truncate(saved_scope_depth);
        self.current_namespace = saved_namespace;
        result
    }

    /// [`Self::run_compiled_call`] with arguments the caller gave up: they go
    /// to the code as they are (see `JitCompiledFunction::call_owned`). The
    /// call's frame leaves out a parameter the code gives up at its last
    /// read, which nothing that looks names up reads.
    fn run_compiled_call_owned(
        &mut self,
        function_id: u32,
        compiled: &crate::lang::runtime::jit::JitCompiledFunction,
        args: Vec<Val>,
    ) -> Result<Val, String> {
        if !compiled.needs_vm_scope() {
            let _jit_guard =
                crate::lang::runtime::jit::enter_jit_vm_ptr(self as *mut VirtualMachine);
            return compiled.call_owned(args);
        }
        let saved_namespace = self.current_namespace.clone();
        let saved_scope_depth = self.scope_stack.len();
        self.push_compiled_frame(function_id, compiled.frame_args(&args, 0))
            .map_err(|err| err.to_string())?;

        let result = {
            let _jit_guard =
                crate::lang::runtime::jit::enter_jit_vm_ptr(self as *mut VirtualMachine);
            compiled.call_owned(args)
        };
        self.scope_stack.truncate(saved_scope_depth);
        self.current_namespace = saved_namespace;
        result
    }

    pub fn try_jit_lambda_call(&mut self, lambda_val: &Val, args: &[Val]) -> VmResult<Option<Val>> {
        Ok(self
            .try_jit_lambda_call_given(lambda_val, args.to_vec(), None)?
            .ok())
    }

    /// [`Self::try_jit_lambda_call`] with arguments the caller gives up, as
    /// `reduce` gives up its accumulator. When compiled code runs the call,
    /// it gets them as they are, so a collection the caller held alone is
    /// the compiled code's alone, and a writer it hands it to on its last
    /// read writes it in place. `Ok(Err(args))` hands the arguments back for
    /// the interpreter when there is no compiled code to run.
    ///
    /// A loop that calls the same lambda for each item passes its `cache`:
    /// once a call has found compiled code, the loop's later calls whose
    /// arguments fit it go straight to it (see [`CompiledLambdaEntry`]).
    pub(crate) fn try_jit_lambda_call_given(
        &mut self,
        lambda_val: &Val,
        args: Vec<Val>,
        cache: Option<&LambdaCallCache>,
    ) -> VmResult<Result<Val, Vec<Val>>> {
        self.poll_execution_cancelled()?;
        self.ready_to_run_closure();
        // A `where` predicate stays on the interpreter, where every
        // instruction and native call is checked.
        if self.in_constraint_predicate() {
            return Ok(Err(args));
        }
        let lambda_info = match lambda_val {
            Val::Box(boxed_val) => boxed_val
                .as_any()
                .downcast_ref::<crate::lang::bytecode::LambdaInfo>(),
            _ => None,
        };
        let Some(lambda_info) = lambda_info else {
            return Ok(Err(args));
        };
        if lambda_info.is_lazy_param {
            return Ok(Err(args));
        }

        // The code an earlier call of this loop ran by, when these
        // arguments fit it as theirs did. An entry is only cached after
        // `runs_direct` succeeded for this closure and these argument tags.
        let mut args = args;
        if let Some(cache) = cache
            && args.len() == lambda_info.parameters.len()
        {
            let found = cache.borrow().as_ref().map(|entry| {
                let mut effective = Vec::with_capacity(entry.captures.len() + args.len());
                effective.extend_from_slice(&entry.captures);
                (Arc::clone(&entry.compiled), entry.captures.len(), effective)
            });
            if let Some((compiled, captures_len, mut effective)) = found {
                effective.append(&mut args);
                if compiled.matches_args(&effective) && compiled.can_start() {
                    return self
                        .run_compiled_lambda(lambda_info, &compiled, captures_len, effective)
                        .map(Ok);
                }
                args = effective.split_off(captures_len);
                *cache.borrow_mut() = None;
            }
        }

        // A lambda with overloads runs the signature its call reaches,
        // unless these arguments reach its own code as they are.
        if lambda_info
            .overloads
            .as_deref()
            .is_some_and(|name| !self.runs_direct(lambda_info, name, &args))
        {
            return Ok(Err(args));
        }

        // Counted before anything is built for the call: a lambda far from
        // compiling, or one that can't be, costs a lookup here and no more.
        let Some(prior_calls) = self.jit.admit_lambda_call(lambda_info) else {
            return Ok(Err(args));
        };

        // One argument per parameter. Arguments that already fit are used as
        // they are; others are fitted on a copy, and the originals go back
        // to the interpreter if nothing compiled runs.
        let arity = lambda_info.parameters.len();
        let (normalized_args, original) = if args.len() == arity {
            (args, None)
        } else {
            let normalized = (0..arity)
                .map(|idx| args.get(idx).cloned().unwrap_or(Val::Null))
                .collect();
            (normalized, Some(args))
        };
        let give_back = |normalized: Vec<Val>, original: Option<Vec<Val>>| {
            Ok(Err(original.unwrap_or(normalized)))
        };

        let mut captures = Vec::with_capacity(lambda_info.capture_vars.len());
        for name in &lambda_info.capture_vars {
            let Some(value) = lambda_info.closure_env.get(name) else {
                return give_back(normalized_args, original);
            };
            captures.push(value.clone());
        }

        let program = Arc::clone(&self.program);
        let shadows = self.native_core_shadows();
        let Some((compiled, effective_args)) = self
            .jit
            .compiled_lambda(
                &program,
                lambda_info,
                &normalized_args,
                &captures,
                prior_calls,
                CallNames::new(&self.namespace_variables, &self.core_functions, &shadows),
            )
            .map_err(|msg| VmError::RuntimeError(RuntimeError::new(msg)))?
        else {
            return give_back(normalized_args, original);
        };
        // Too deep in the stack to start compiled code: the interpreter runs
        // the call (see `JitCompiledFunction::try_call`).
        if !compiled.can_start() {
            crate::lang::runtime::jit::increment_lambda_fallback_count();
            return give_back(normalized_args, original);
        }
        // `JitTypeTag::TypedMap` checks `$type` without `is_tagged_wrapper`, so
        // a foreign map carrying a `Result` tag stays out of the loop cache on
        // a direct-local closure rather than matching a nested `Result` wrapper.
        let cacheable = lambda_info.overloads.is_none()
            || !normalized_args.iter().any(|arg| {
                matches!(
                    arg,
                    Val::Map(map)
                        if matches!(
                            crate::val::tagged_type_name(map),
                            Some("::hot::type/Result.Err" | "::hot::type/Result.Ok")
                        )
                )
            });
        // Only the compiled call's arguments hold the values from here.
        drop(normalized_args);
        drop(original);
        let captures_len = captures.len();
        if let Some(cache) = cache
            && cacheable
        {
            *cache.borrow_mut() = Some(CompiledLambdaEntry {
                compiled: Arc::clone(&compiled),
                captures,
            });
        }
        self.run_compiled_lambda(lambda_info, &compiled, captures_len, effective_args)
            .map(Ok)
    }

    /// Run `compiled`, a lambda's code, on `effective_args`: its captures,
    /// then its parameters, which it gets as they are.
    fn run_compiled_lambda(
        &mut self,
        lambda_info: &crate::lang::bytecode::LambdaInfo,
        compiled: &crate::lang::runtime::jit::JitCompiledFunction,
        captures_len: usize,
        effective_args: Vec<Val>,
    ) -> VmResult<Val> {
        let was_halted = self.has_failed() || self.has_cancelled();
        let result = if compiled.needs_vm_scope() {
            let saved_namespace = std::mem::replace(
                &mut self.current_namespace,
                lambda_info.defining_namespace.clone(),
            );
            // The compiled lambda's frame, as an interpreted lambda call has:
            // its parameters, then what it captured.
            let saved_scope_depth = self.scope_stack.len();
            let mut frame = LexicalScope::compiled_frame(
                CompiledBindings {
                    params: ParamNames::Lambda(lambda_info.code()),
                    args: compiled.frame_args(&effective_args, captures_len),
                    captured: lambda_info.closure_env.clone(),
                },
                false,
            );
            frame.link = lambda_info.defining_frame;
            frame.family = lambda_info.family.clone();
            self.scope_stack.push(frame);
            // Install JIT_VM_PTR only after all `&mut self` mutations finish
            // so the raw pointer stays valid under Stacked Borrows, and restore
            // via RAII guard even on resumed helper panic unwinds.
            let result = {
                let _jit_guard =
                    crate::lang::runtime::jit::enter_jit_vm_ptr(self as *mut VirtualMachine);
                crate::lang::runtime::jit::call_compiled_lambda_owned(compiled, effective_args)
            };
            self.scope_stack.truncate(saved_scope_depth);
            self.current_namespace = saved_namespace;
            result
        } else {
            // Code that never looks up a name or runs other Hot code needs
            // neither the call's frame nor its namespace.
            let _jit_guard =
                crate::lang::runtime::jit::enter_jit_vm_ptr(self as *mut VirtualMachine);
            crate::lang::runtime::jit::call_compiled_lambda_owned(compiled, effective_args)
        };

        let result = result.map_err(|msg| VmError::RuntimeError(RuntimeError::new(msg)))?;
        self.propagate_jit_halt(was_halted)?;
        Ok(result)
    }

    /// Depth- and stack-guarded entry point for user-function execution.
    ///
    /// Every path that runs a user function's bytecode funnels through here
    /// (register `Call` dispatch, `CallUserFunction`, JIT re-entry via
    /// `hot_jit_call_vm`, lazy-thunk evaluation), so this is where recursion
    /// is bounded. The name-dispatch path has its own `function_call_depth`
    /// counter, but calls routed through `CallUserFunction` or thunks bypass
    /// it — without this guard, 100k-deep recursion kills the process with a
    /// native stack overflow (which bypasses catch_unwind) instead of
    /// returning a structured error.
    fn execute_user_function(&mut self, function_id: u32, args: CallArgs<'_>) -> VmResult<Val> {
        // Arguments the call site proved, for this call's prologue only. Take
        // them before anything can return early, so a failed call can't leave
        // them for a later one.
        let proven = self
            .pending_proven
            .take()
            .filter(|(id, _)| *id == function_id);
        let max_depth = max_recursion_depth();
        if self.user_function_depth >= max_depth {
            return Err(VmError::runtime(recursion_limit_message(
                self.user_function_depth,
                max_depth,
            )));
        }
        if crate::lang::runtime::limits::vm_stack_exhausted() {
            return Err(VmError::runtime(
                crate::lang::runtime::limits::stack_budget_exhausted_message(),
            ));
        }
        // A `where` predicate has its own, smaller call-depth budget.
        self.check_constraint_depth()?;
        if let Some(result) = self.call_wrapped_native(function_id, args.as_slice()) {
            return result;
        }

        let saved_proven = std::mem::replace(&mut self.entry_proven, proven);
        self.user_function_depth += 1;
        let result = self.execute_user_function_impl(function_id, args);
        self.user_function_depth -= 1;
        self.entry_proven = saved_proven;
        if result.is_err() {
            // A call that failed after its `ProvenArgs` never reached the
            // callee; its proof must not reach whatever the caller runs next.
            self.pending_proven = None;
        }
        result
    }

    /// Start tracing an inline flow of `flow_type`, as a call named for the
    /// callable it was inlined from (`origin`) or for its flow type: emit its
    /// `call:start` event. Returns the call's id and start time, for
    /// [`Self::trace_inline_flow_stop`].
    fn trace_inline_flow_start(
        &self,
        flow_type: FlowType,
        flow_id: Uuid,
        origin: Option<&str>,
        source: Option<&crate::lang::bytecode::SourceLocation>,
    ) -> (Option<Uuid>, Option<chrono::DateTime<chrono::Utc>>) {
        let (Some(emitter), Some(execution_context)) = (&self.emitter, &self.execution_context)
        else {
            return (None, None);
        };
        let call_id = Uuid::now_v7();
        let start_time = chrono::Utc::now();
        let parent_call_id = self.call_stack.last().map(|ctx| ctx.call_id);
        let call_depth = self.call_stack.len();
        let runtime_path = self.build_runtime_path();

        // Traced call name for the inline flow. Flows the compiler inlined
        // from a named callable (e.g. `if()`) carry that name so call-trace
        // search still finds them; ordinary flows get a synthetic name.
        let function_name = match origin {
            Some(name) => name.to_owned(),
            None => match flow_type {
                FlowType::Serial => "<serial>".to_string(),
                FlowType::Parallel => "<parallel>".to_string(),
                FlowType::Cond => "<cond>".to_string(),
                FlowType::CondAll => "<cond-all>".to_string(),
                FlowType::Pipe => "<pipe>".to_string(),
                FlowType::Match => "<match>".to_string(),
                FlowType::MatchAll => "<match-all>".to_string(),
            },
        };

        // Build flow info with inline marker
        let flow_type_str = match flow_type {
            FlowType::Serial => "serial",
            FlowType::Parallel => "parallel",
            FlowType::Cond => "cond",
            FlowType::CondAll => "cond-all",
            FlowType::Pipe => "pipe",
            FlowType::Match => "match",
            FlowType::MatchAll => "match-all",
        };
        let mut flow_map = ValIndexMap::default();
        flow_map.insert(Val::from("type"), Val::from(flow_type_str.to_string()));
        if origin.is_some() {
            // Compiler-inlined named callable (e.g. `if()`): mirror the flow
            // shape these calls emitted before inlining, when they executed
            // as `fn cond` functions ({type: "cond", fn: true}).
            flow_map.insert(Val::from("fn"), Val::Bool(true));
        } else {
            flow_map.insert(Val::from("flow_id"), Val::from(flow_id.to_string()));
            flow_map.insert(Val::from("inline"), Val::Bool(true));
        }

        let start_event = crate::lang::emitter::EngineEvent::call_start(
            execution_context,
            call_id,
            parent_call_id,
            function_name.clone(),
            function_name, // static_scope same as function_name for inline flows
            runtime_path.unwrap_or_else(|| format!("run_{}", execution_context.run_id)),
            call_depth,
            vec![], // No args for inline flows
            source,
            start_time,
            Some(Val::map(flow_map)),
        );
        emitter.emit(start_event);

        (Some(call_id), Some(start_time))
    }

    /// Finish tracing the inline flow `flow_context`, which produced
    /// `result`: emit its `call:stop` event.
    fn trace_inline_flow_stop(&self, flow_context: &FlowContext, result: &Val) {
        if let Some(call_id) = flow_context.call_id
            && let (Some(emitter), Some(execution_context)) =
                (&self.emitter, &self.execution_context)
        {
            let end_time = chrono::Utc::now();
            let duration_us = flow_context
                .start_time
                .map(|start| (end_time - start).num_microseconds().unwrap_or(0))
                .unwrap_or(0);

            let stop_event = crate::lang::emitter::EngineEvent::call_stop(
                execution_context,
                call_id,
                Some(result.clone()),
                None, // No error
                end_time,
                duration_us,
            );
            emitter.emit(stop_event);
        }
    }

    /// Compiled code of a traced call entered an inline flow: trace it, and
    /// open its flow context, which the calls it makes report as theirs.
    pub(crate) fn begin_compiled_flow(
        &mut self,
        flow_type: FlowType,
        origin: Option<&str>,
        source: Option<&crate::lang::bytecode::SourceLocation>,
    ) {
        let (flow_id, (call_id, start_time)) = match self.call_tracing() {
            CallTracing::Recording => {
                let flow_id = Uuid::now_v7();
                let started = self.trace_inline_flow_start(flow_type, flow_id, origin, source);
                (flow_id, started)
            }
            // The run passed its cap since this code was entered.
            CallTracing::Counting => {
                self.count_call();
                (Uuid::nil(), (None, None))
            }
            CallTracing::Off => (Uuid::nil(), (None, None)),
        };
        self.flow_contexts.push(FlowContext {
            flow_id,
            call_id,
            start_time,
            flow_type,
            _result_modifier: FlowResultModifier::One,
            _flow_variables: Vec::new(),
            flow_variable_refs: Vec::new(),
            cond_branch_results: Vec::new(),
            cond_branch_executed: false,
            current_branch: None,
            pipe_step_results: Vec::new(),
            parallel: None,
        });
    }

    /// Compiled code ended the inline flow [`Self::begin_compiled_flow`]
    /// opened, with `result`: close its flow context and trace its end.
    pub(crate) fn end_compiled_flow(&mut self, result: &Val) {
        if let Some(flow_context) = self.flow_contexts.pop() {
            self.trace_inline_flow_stop(&flow_context, result);
        }
    }

    /// Compiled code entered branch `branch` of the inline flow it opened,
    /// or left it (`None`).
    pub(crate) fn set_compiled_flow_branch(&mut self, branch: Option<Arc<str>>) {
        if let Some(flow_context) = self.flow_contexts.last_mut() {
            flow_context.current_branch = branch;
        }
    }

    /// How many flow contexts are open, for [`Self::close_flows_from`].
    pub(crate) fn flow_context_depth(&self) -> usize {
        self.flow_contexts.len()
    }

    /// Close the flow contexts opened since there were `depth`, untraced, as
    /// the interpreter leaves those a self tail call or an early return
    /// jumps out of.
    pub(crate) fn close_flows_from(&mut self, depth: usize) {
        self.flow_contexts.truncate(depth);
    }

    /// When calls are traced, start tracing a call of `function_id` with
    /// `args`: push its call context, and emit its `call:start` event or count
    /// it. Returns the call's id, for [`Self::end_traced_call`].
    fn begin_traced_call(&mut self, function_id: FunctionId, args: &[Val]) -> Option<Uuid> {
        let call_depth = self.call_stack.len() + self.native_calls_open;
        let start_time = match self.call_tracing() {
            CallTracing::Off => return None,
            CallTracing::Counting => {
                self.count_call();
                self.call_stack.push(CallContext {
                    call_id: Uuid::nil(),
                    function: function_id,
                    call_depth,
                    start_time: chrono::DateTime::UNIX_EPOCH,
                });
                return Some(Uuid::nil());
            }
            CallTracing::Recording => {
                self.run_start_time
                    + chrono::Duration::from_std(self.run_start_instant.elapsed())
                        .unwrap_or(chrono::Duration::zero())
            }
        };
        let program = Arc::clone(&self.program);
        let function_info = program.functions.get(function_id as usize)?;
        let function_name = &function_info.name;
        let parent_call_id = self.call_stack.last().map(|ctx| ctx.call_id);
        let call_id = Uuid::now_v7();
        self.call_stack.push(CallContext {
            call_id,
            function: function_id,
            call_depth,
            start_time,
        });

        if let (Some(emitter), Some(execution_context)) = (&self.emitter, &self.execution_context) {
            let runtime_path = self.build_runtime_path();

            // Build flow value - prioritize function's defined flow type, fall back to flow context
            // Serial is the default, so we only emit flow info for parallel, cond, cond_all, and pipe
            let flow = if let Some(fn_flow_type) = function_info.flow_type {
                // Function is defined as a flow function (e.g., `fn cond`, `fn parallel`)
                let flow_type_str = match fn_flow_type {
                    FlowType::Serial => None, // Serial is default, no pill needed
                    FlowType::Parallel => Some("parallel"),
                    FlowType::Cond => Some("cond"),
                    FlowType::CondAll => Some("cond-all"),
                    FlowType::Pipe => Some("pipe"),
                    FlowType::Match => Some("match"),
                    FlowType::MatchAll => Some("match-all"),
                };
                flow_type_str.map(|flow_type_str| {
                    let mut map = ValIndexMap::default();
                    map.insert(Val::from("type"), Val::from(flow_type_str.to_string()));
                    map.insert(Val::from("fn"), Val::Bool(true)); // Mark as function-level flow
                    Val::map(map)
                })
            } else {
                // Check if we're inside an inline flow context
                self.flow_contexts.last().and_then(|ctx| {
                    let flow_type_str = match ctx.flow_type {
                        FlowType::Serial => return None, // Serial is default, no pill needed
                        FlowType::Parallel => "parallel",
                        FlowType::Cond => "cond",
                        FlowType::CondAll => "cond-all",
                        FlowType::Pipe => "pipe",
                        FlowType::Match => "match",
                        FlowType::MatchAll => "match-all",
                    };
                    let mut map = ValIndexMap::default();
                    map.insert(Val::from("type"), Val::from(flow_type_str.to_string()));
                    map.insert(Val::from("flow_id"), Val::from(ctx.flow_id.to_string()));
                    // Include branch name if we're inside a cond/match branch
                    if let Some(branch) = &ctx.current_branch {
                        map.insert(Val::from("branch"), Val::from(branch.clone()));
                    }
                    Some(Val::map(map))
                })
            };

            let start_event = crate::lang::emitter::EngineEvent::call_start(
                execution_context,
                call_id,
                parent_call_id,
                function_name.to_owned(),
                function_name.to_owned(), // static_scope
                runtime_path.unwrap_or_else(|| format!("run_{}", execution_context.run_id)),
                call_depth,
                args.to_vec(),
                function_info.source.as_ref(),
                start_time,
                flow,
            );
            emitter.emit(start_event);
        }
        Some(call_id)
    }

    /// Finish tracing call `call_id` (from [`Self::begin_traced_call`]),
    /// which returned `result`: pop its call context and emit its
    /// `call:stop` event.
    fn end_traced_call(&mut self, call_id: Option<Uuid>, result: &Val) {
        if call_id.is_some_and(|id| id.is_nil()) {
            self.call_stack.pop();
            return;
        }
        // Only do duration calculation and event emission when emitter is attached
        if let (Some(emitter), Some(execution_context), Some(cid)) =
            (&self.emitter, &self.execution_context, call_id)
        {
            // Calculate duration before popping call context
            let (end_time, duration_us) = if let Some(call_ctx) = self.call_stack.last() {
                let end = chrono::Utc::now();
                let duration = (end - call_ctx.start_time).num_microseconds().unwrap_or(0);
                (end, duration)
            } else {
                (chrono::Utc::now(), 0)
            };

            // Pop call context from stack
            self.call_stack.pop();

            // Emit call:stop event
            let stop_event = crate::lang::emitter::EngineEvent::call_stop(
                execution_context,
                cid,
                Some(result.clone()),
                None, // No error since we're returning success
                end_time,
                duration_us,
            );
            emitter.emit(stop_event);
        }
    }

    /// The name of the function whose instructions ran last.
    fn current_debug_function_name(&self) -> Option<&str> {
        self.current_debug_function
            .and_then(|id| self.program.functions.get(id as usize))
            .map(|function| function.name.as_str())
    }

    /// How many instructions a function holds.
    fn function_size(&self, function_id: u32) -> usize {
        let function = self.program.functions.get(function_id as usize);
        function.map_or(0, |function| function.instructions.len())
    }

    /// Log how compiling a function went, and stop trying one that can't be
    /// compiled. Whether there is compiled code now.
    fn note_jit_compile(
        &mut self,
        function_name: &str,
        function_id: FunctionId,
        result: Result<(), String>,
    ) -> bool {
        let Err(err) = result else {
            tracing::debug!("[JIT] compiled '{}' (id={})", function_name, function_id);
            return true;
        };
        tracing::debug!(
            "[JIT] compilation skipped for '{}' (id={}, reason={}): {}",
            function_name,
            function_id,
            super::jit::jit_bailout_reason(&err),
            err
        );
        super::jit::increment_jit_bailout_count();
        if !super::jit::is_retryable_jit_bailout(&err) {
            self.jit.mark_do_not_jit(function_id);
        }
        false
    }

    fn execute_user_function_impl(
        &mut self,
        function_id: u32,
        mut args: CallArgs<'_>,
    ) -> VmResult<Val> {
        if let Some(message) = self.constructor_arity_error(function_id, args.as_slice().len()) {
            return Err(VmError::runtime(message));
        }
        if self.jit.config.is_enabled() && !self.in_constraint_predicate() {
            let instructions = self.function_size(function_id);
            self.jit
                .record_call(function_id, instructions, args.as_slice());

            let was_halted = self.has_failed() || self.has_cancelled();
            if let Some(result) = self.try_jit_call(function_id, &mut args).map_err(|msg| {
                VmError::RuntimeError(
                    RuntimeError::new(msg).with_instruction_pointer(self.instruction_pointer),
                )
            })? {
                self.propagate_jit_halt(was_halted)?;
                return Ok(result);
            }

            let program = Arc::clone(&self.program);
            let function_info = program.functions.get(function_id as usize).ok_or_else(|| {
                VmError::runtime(format!("Function with ID {} not found", function_id))
            })?;
            let function_name = &function_info.name;

            if self.jit.should_compile_now(function_id, args.as_slice())
                && !self.jit_blocked_by_overload_dispatch(function_id)
            {
                let shadows = self.native_core_shadows();
                let param_arrows = self.param_arrows(function_id);
                let tracing = self.call_tracing();
                let compile_result = self.jit.compile_function(
                    &program,
                    function_id,
                    function_info,
                    args.as_slice(),
                    CallNames::new(&self.namespace_variables, &self.core_functions, &shadows)
                        .tracing(tracing)
                        .param_arrows(&param_arrows),
                );

                if self.note_jit_compile(function_name, function_id, compile_result)
                    && let Some(result) =
                        self.try_jit_call(function_id, &mut args).map_err(|msg| {
                            VmError::RuntimeError(
                                RuntimeError::new(msg)
                                    .with_instruction_pointer(self.instruction_pointer),
                            )
                        })?
                {
                    self.propagate_jit_halt(was_halted)?;
                    return Ok(result);
                }
            }
        }

        let program = Arc::clone(&self.program);
        let function_info = program.functions.get(function_id as usize).ok_or_else(|| {
            VmError::runtime(format!("Function with ID {} not found", function_id))
        })?;
        let function_name = &function_info.name;
        let function_arity = function_info.arity;
        let function_param_names = &function_info.param_names;
        let function_is_variadic = function_info.is_variadic;
        let function_has_instructions = !function_info.instructions.is_empty();
        let function_instructions_len = function_info.instructions.len();

        let call_id = self.begin_traced_call(function_id, args.as_slice());

        {
            // Check arity (basic validation)
            let arg_count = args.as_slice().len();
            if !function_is_variadic && arg_count != function_arity as usize {
                tracing::trace!(
                    "⚠️  VM: Argument mismatch for function '{}': expected {}, got {}",
                    function_name,
                    function_arity,
                    arg_count
                );

                // Be lenient with argument mismatches during test execution; the
                // adjustment below preserves current dispatch behavior.
                tracing::trace!(
                    "VM: Handling argument mismatch for function '{}' (expected {}, got {})",
                    function_name,
                    function_arity,
                    arg_count
                );
                // Continue with argument adjustment
            }

            // Ensure at least a global namespace scope exists (defensive)
            if self.scope_stack.is_empty() {
                self.scope_stack.push(LexicalScope::root_namespace());
                // Ensure ns exists for current namespace (avoid simultaneous borrow of self)
                let cur_ns = self.current_namespace.clone();
                let _ = self.ensure_namespace_has_ns_variable(&cur_ns);
            }

            // Create a new scope for function execution
            let mut function_scope = LexicalScope::new(
                crate::lang::bytecode::ScopeType::Function,
                Some(self.scope_stack.len()),
            );
            let is_boundary = !self.program.local_functions.contains(&function_id);
            function_scope.is_boundary = is_boundary;
            function_scope.function = Some(function_id);
            let closure_link = if is_boundary {
                None
            } else {
                self.closure_scope_link(function_id)
            };
            function_scope.link = closure_link;

            // Bind parameters to arguments (handle argument count mismatch gracefully)
            // For variadic functions, the last param collects all remaining args as a Vec
            let variadic_param_index = if function_is_variadic {
                function_param_names.len().saturating_sub(1)
            } else {
                usize::MAX // No variadic param
            };

            for (i, param_name) in function_param_names.iter().enumerate() {
                if function_is_variadic && i == variadic_param_index {
                    // This is the variadic parameter - collect all remaining args into a Vec
                    let variadic_args: Vec<Val> = args.bind_rest(i);
                    let variadic_len = variadic_args.len();
                    function_scope
                        .variables
                        .insert(param_name.clone(), Val::vec(variadic_args));
                    tracing::trace!(
                        "VM: Bound variadic parameter '{}' with {} args (starting from index {})",
                        param_name,
                        variadic_len,
                        i
                    );
                } else if i < arg_count {
                    // Non-variadic parameter with a provided arg: moved in
                    // when the caller gave its arguments up
                    function_scope
                        .variables
                        .insert(param_name.clone(), args.bind(i));
                } else {
                    // Missing argument - provide default value
                    function_scope
                        .variables
                        .insert(param_name.clone(), Val::Null);
                    tracing::trace!(
                        "VM: Using default value (Null) for missing parameter: {}",
                        param_name
                    );
                }
            }

            // Push the function scope
            let saved_scope_depth = self.scope_stack.len();
            self.scope_stack.push(function_scope);

            // Switch to the function's namespace, keeping the caller's to
            // return to. A call within one namespace, the usual case, has
            // nothing to switch or restore: only its `ns` variable is checked.
            let function_namespace = function_name
                .rfind('/')
                .map(|namespace_end| &function_name[..namespace_end]);
            let mut saved_namespace: Option<String> = None;
            if let Some(namespace) = function_namespace {
                if namespace != self.current_namespace {
                    tracing::trace!(
                        "VM: Switching to function namespace '{}' for function '{}'",
                        namespace,
                        function_name
                    );
                    saved_namespace = Some(std::mem::replace(
                        &mut self.current_namespace,
                        namespace.to_string(),
                    ));
                }

                // Ensure the function's namespace has a ns variable pointing to itself
                if let Err(err) = self.ensure_namespace_has_ns_variable(namespace) {
                    self.scope_stack.truncate(saved_scope_depth);
                    if let Some(saved_namespace) = saved_namespace {
                        self.current_namespace = saved_namespace;
                    }
                    return Err(err);
                }
            }
            // Parameters live in the function scope only. They are never
            // written to the namespace, where other functions would see them.

            // Push a disjoint register frame for this call so caller and
            // recursive frames never share or clobber register slots.
            let saved_register_base = self.register_base;
            let saved_register_count_for_call = self.registers.len();
            let needed = function_info.register_count as usize;
            self.register_base = saved_register_count_for_call;
            self.ensure_register_capacity(saved_register_count_for_call + needed);
            // Prevent outer branch skipping from leaking into function execution
            let saved_skip_flag = self.skip_until_branch_end;
            self.skip_until_branch_end = None;
            let saved_skip_cond_flow = self.skip_remaining_cond_flow;
            self.skip_remaining_cond_flow = None;

            // Save flow context depth for TCO cleanup - tail calls may leave stale contexts
            let saved_flow_context_depth = self.flow_contexts.len();
            // The caller's open flows end here: a binding the body makes,
            // a checked parameter included, belongs to this call alone.
            let saved_flow_frame_base =
                std::mem::replace(&mut self.flow_frame_base, saved_flow_context_depth);

            let result = if !function_has_instructions {
                // No instructions compiled yet - this is expected for now
                // Return a placeholder indicating execution occurred
                // Function has no instructions - return Null
                tracing::warn!("VM: Function '{}' has no instructions", function_name);
                Ok(Val::Null) // Return Null instead of placeholder string
            } else {
                // Execute the actual function instructions
                // Function has instructions - execute them

                // Store function name for debug correlation
                self.current_debug_function = Some(function_id);
                tracing::trace!(
                    "VM: Function '{}' has {} instructions",
                    function_name,
                    function_instructions_len
                );

                // TCO Loop: Execute instructions, and if we get a TailCall result,
                // update parameters and re-execute instead of recursing.
                // Parameters were already bound into the function scope above,
                // so only actual tail-call iterations rebind.
                let mut tail_args: Option<Vec<Val>> = None;
                // The body runs in a closure so that an error still reaches
                // the cleanup below. A caller that contains the error (a JIT
                // trampoline, `contain`) then carries on with its own
                // namespace, scopes and registry bindings.
                (|| -> VmResult<Val> {
                    Ok(loop {
                        if let Some(mut current_args) = tail_args.take() {
                            // The iteration before is over, as a call that
                            // returned would be: drop this frame's register values
                            // so collections have no lingering extra reference.
                            for slot in &mut self.registers[self.register_base..] {
                                *slot = Val::Null;
                            }
                            // A tail call is a new call: a fresh frame with the
                            // tail call's args, without the previous
                            // iteration's locals or leftover flow scopes.
                            self.scope_stack.truncate(saved_scope_depth);
                            let mut frame = LexicalScope::new(ScopeType::Function, None);
                            frame.is_boundary = is_boundary;
                            frame.link = closure_link;
                            frame.function = Some(function_id);
                            for (i, param_name) in function_param_names.iter().enumerate() {
                                // The tail call's arguments are this
                                // frame's alone: it binds them by moving.
                                let value = if function_is_variadic && i == variadic_param_index {
                                    // Variadic parameter - collect remaining args
                                    let variadic_args: Vec<Val> = if i < current_args.len() {
                                        current_args.drain(i..).collect()
                                    } else {
                                        vec![]
                                    };
                                    Val::vec(variadic_args)
                                } else if i < current_args.len() {
                                    std::mem::replace(&mut current_args[i], Val::Null)
                                } else {
                                    Val::Null
                                };
                                frame.variables.insert(param_name.clone(), value);
                            }
                            self.scope_stack.push(frame);
                        }

                        // Execute the function instructions - borrow from outer Arc clone
                        let instructions = &function_info.instructions;
                        match self.execute_function_instructions(
                            instructions,
                            &function_info.moves,
                            Some(function_id),
                        )? {
                            FunctionExecutionResult::Value(val) => {
                                // Normal return - exit the loop with the result
                                break val;
                            }
                            FunctionExecutionResult::TailCall {
                                function_id: tail_fn_id,
                                args: new_args,
                            } => {
                                // Tail call optimization: verify it's the same function
                                if tail_fn_id != function_id {
                                    // Cross-function tail call not yet supported, fall back to regular call
                                    tracing::trace!(
                                        "VM: Cross-function tail call from {} to {} - not yet optimized",
                                        function_id,
                                        tail_fn_id
                                    );
                                    // Execute as a regular call
                                    break self
                                        .execute_user_function(tail_fn_id, new_args.into())?;
                                }

                                // The next iteration's prologue skips the
                                // arguments this tail call proved.
                                self.entry_proven = self
                                    .pending_proven
                                    .take()
                                    .filter(|(id, _)| *id == function_id);

                                // TCO cleanup: Reset flow contexts and skip flags from previous iteration
                                // The previous iteration may have left stale flow contexts if it exited
                                // via TailCall before EndFlow was executed (e.g., in cond flows)
                                self.flow_contexts.truncate(saved_flow_context_depth);
                                self.skip_until_branch_end = None;
                                self.skip_remaining_cond_flow = None;

                                // Each tail iteration is semantically a call: record
                                // it so hot TCO loops reach the JIT threshold, and
                                // switch to compiled code mid-loop once available.
                                // Without this, a million-iteration tail loop counts
                                // as ONE call and never compiles.
                                let compiles =
                                    self.jit.config.is_enabled() && !self.in_constraint_predicate();
                                if compiles {
                                    self.jit.record_call(
                                        function_id,
                                        function_info.instructions.len(),
                                        &new_args,
                                    );
                                    if self.jit.should_compile_now(function_id, &new_args)
                                        && !self.jit_blocked_by_overload_dispatch(function_id)
                                    {
                                        let shadows = self.native_core_shadows();
                                        let param_arrows = self.param_arrows(function_id);
                                        let tracing = self.call_tracing();
                                        let compile_result = self.jit.compile_function(
                                            &program,
                                            function_id,
                                            function_info,
                                            &new_args,
                                            CallNames::new(
                                                &self.namespace_variables,
                                                &self.core_functions,
                                                &shadows,
                                            )
                                            .tracing(tracing)
                                            .param_arrows(&param_arrows),
                                        );
                                        self.note_jit_compile(
                                            function_name,
                                            function_id,
                                            compile_result,
                                        );
                                    }
                                    // Compiled code calls helpers that resolve the VM
                                    // through the thread-local pointer; bracket the
                                    // call like try_jit_call does or a mid-loop
                                    // switch to compiled code sees no VM.
                                    let was_halted = self.has_failed() || self.has_cancelled();
                                    // The compiled iteration's frame, as in `try_jit_call`.
                                    self.scope_stack.truncate(saved_scope_depth);
                                    let mut frame = LexicalScope::compiled_frame(
                                        CompiledBindings {
                                            params: ParamNames::Function(
                                                Arc::clone(&self.program),
                                                function_id,
                                            ),
                                            args: new_args.clone(),
                                            captured: Default::default(),
                                        },
                                        is_boundary,
                                    );
                                    frame.link = closure_link;
                                    self.scope_stack.push(frame);
                                    if let Some(compiled) =
                                        self.jit.compiled_function(function_id, &new_args)
                                    {
                                        let call_result = {
                                            let _jit_guard = super::jit::enter_jit_vm_ptr(
                                                self as *mut VirtualMachine,
                                            );
                                            compiled.try_call(&new_args)
                                        };
                                        if let Some(result) = call_result.map_err(|msg| {
                                            VmError::RuntimeError(
                                                RuntimeError::new(msg).with_instruction_pointer(
                                                    self.instruction_pointer,
                                                ),
                                            )
                                        })? {
                                            self.propagate_jit_halt(was_halted)?;
                                            break result;
                                        }
                                    }
                                }

                                // Same function - update args and loop (TCO!)
                                tail_args = Some(new_args);

                                // Continue the loop with updated arguments
                            }
                        }
                    })
                })()
            };

            // An error leaves the body's flow contexts open; drop them with
            // the rest of the call's state.
            if result.is_err() {
                self.flow_contexts.truncate(saved_flow_context_depth);
            }
            self.flow_frame_base = saved_flow_frame_base;

            // Restore scope stack to pre-function depth.
            // This pops the function scope AND any scopes leaked by flow constructs
            // (cond, match, etc.) during instruction execution.
            self.scope_stack.truncate(saved_scope_depth);

            // Restore skip flags after function execution
            self.skip_until_branch_end = saved_skip_flag;
            self.skip_remaining_cond_flow = saved_skip_cond_flow;

            // Pop the callee's register frame, dropping all values it wrote
            // so collections hold no lingering references past the call.
            self.registers.truncate(saved_register_count_for_call);
            self.register_base = saved_register_base;

            // Restore the caller's namespace, if the call left it
            let restored = match saved_namespace {
                Some(saved_namespace) => {
                    tracing::trace!(
                        "VM: Restoring namespace from '{}' to '{}'",
                        self.current_namespace,
                        saved_namespace
                    );
                    // Ensure the restored namespace has a ns variable pointing to itself
                    let restored = self.ensure_namespace_has_ns_variable(&saved_namespace);
                    self.current_namespace = saved_namespace;
                    restored
                }
                None => Ok(()),
            };
            let result = result?;
            restored?;
            self.check_moved_read()?;

            self.end_traced_call(call_id, &result);

            Ok(result)
        }
    }

    /// Convert value to string (safe for template literals to avoid recursion)
    pub fn value_to_string(&self, val: &Val) -> String {
        match val {
            Val::Str(s) => (**s).to_owned(),
            Val::Null => String::new(),
            _ => val.to_string(),
        }
    }

    /// Look up a core variable by name (variables with core: true metadata)
    fn lookup_core_variable(&self, var_name: &str) -> Option<Val> {
        tracing::trace!(
            "VM: Looking up core variable '{}' in registry with {} entries",
            var_name,
            self.core_variables.len()
        );

        // Use the dedicated core variables registry for fast lookup
        if let Some(core_var_info) = self.core_variables.get(var_name) {
            tracing::trace!(
                "VM: Found core variable '{}' from namespace '{}': {:?}",
                var_name,
                core_var_info.namespace_path,
                core_var_info.variable_type
            );

            // Convert the AST Value to a runtime Val
            match &core_var_info.value {
                crate::lang::ast::Value::Val(val, _) => Some(val.clone()),
                crate::lang::ast::Value::Fn(_) => {
                    // A function value, as `::ns/name` loads it (see
                    // `LoadFunctionRef`): `add` is a `Fn`, not a `Str`.
                    Some(crate::lang::runtime::function_ref::function_ref(format!(
                        "{}/{}",
                        core_var_info.namespace_path, var_name
                    )))
                }
                crate::lang::ast::Value::TypeDef(_) => {
                    // For TypeDef values (like Vec, Map, etc.), return a function reference
                    // that points to the hotlib implementation
                    Some(Val::from(format!(
                        "{}/{}",
                        core_var_info.namespace_path, var_name
                    )))
                }
                _ => {
                    tracing::trace!(
                        "VM: Core variable '{}' has unsupported value type: {:?}",
                        var_name,
                        core_var_info.value
                    );
                    None
                }
            }
        } else {
            tracing::trace!(
                "VM: Core variable '{}' not found. Registry has {} entries",
                var_name,
                self.core_variables.len()
            );
            None
        }
    }

    /// Convert AST Value to runtime Val
    pub fn convert_ast_value_to_runtime_val(
        &mut self,
        ast_value: &crate::lang::ast::Value,
    ) -> VmResult<Val> {
        match ast_value {
            crate::lang::ast::Value::Val(val, _metadata) => {
                // Direct Val conversion - resolve any variable references
                self.resolve_variable_references_in_val(val)
            }
            crate::lang::ast::Value::Fn(_function_defs) => Ok(Val::Null),
            crate::lang::ast::Value::FnCall(fn_call) => {
                // Execute the function call and return its result
                self.execute_fncall_ast(fn_call)
            }
            crate::lang::ast::Value::Ref(reference) => {
                // Reference - convert to appropriate runtime value
                match reference {
                    crate::lang::ast::Ref::Var(var_ref) => {
                        // Resolve variable value from VM and apply deep path if present
                        let name = var_ref.var.sym.name();
                        let mut value = match self.lookup_variable(name) {
                            Ok(v) => v,
                            Err(_) => self.unified_variable_lookup(name)?,
                        };

                        if let Some(deep_path) = &var_ref.var.deep_path {
                            let mut parts: Vec<crate::lang::ast::DeepPathPart> = Vec::new();
                            Self::collect_deep_path_parts(deep_path, &mut parts);
                            for part in parts {
                                match part {
                                    crate::lang::ast::DeepPathPart::Key(k) => {
                                        match value {
                                            Val::Map(ref m) => {
                                                value = m
                                                    .get(&Val::from(k.clone()))
                                                    .cloned()
                                                    .unwrap_or(Val::Null);
                                            }
                                            Val::Null => { /* remain null */ }
                                            _ => {
                                                return Err(VmError::runtime(format!(
                                                    "Cannot access key '{}' on non-map value",
                                                    k
                                                )));
                                            }
                                        }
                                    }
                                    crate::lang::ast::DeepPathPart::Index(i) => match value {
                                        Val::Vec(ref v) => {
                                            value = v.get(i).cloned().unwrap_or(Val::Null);
                                        }
                                        Val::Map(ref m) => {
                                            value = m
                                                .get(&Val::Int(i as i64))
                                                .cloned()
                                                .unwrap_or(Val::Null);
                                        }
                                        Val::Bytes(ref b) => {
                                            value = b
                                                .get(i)
                                                .map(|byte| Val::Int(*byte as i64))
                                                .unwrap_or(Val::Null);
                                        }
                                        _ => {
                                            return Err(VmError::runtime(format!(
                                                "Cannot access index {} on non-vector/bytes value",
                                                i
                                            )));
                                        }
                                    },
                                    crate::lang::ast::DeepPathPart::DynamicIndex(var_name) => {
                                        // Resolve the variable to get the actual index/key
                                        let index_val = match self.lookup_variable(&var_name) {
                                            Ok(v) => v,
                                            Err(_) => self.unified_variable_lookup(&var_name)?,
                                        };
                                        match (&value, &index_val) {
                                            (Val::Map(m), key) => {
                                                value = m.get(key).cloned().unwrap_or(Val::Null);
                                            }
                                            (Val::Vec(v), Val::Int(i)) => {
                                                if *i < 0 {
                                                    value = Val::Null;
                                                } else {
                                                    value = v
                                                        .get(*i as usize)
                                                        .cloned()
                                                        .unwrap_or(Val::Null);
                                                }
                                            }
                                            (Val::Str(s), Val::Int(i)) => {
                                                if *i < 0 {
                                                    value = Val::Null;
                                                } else {
                                                    value = s
                                                        .chars()
                                                        .nth(*i as usize)
                                                        .map(|c| Val::from(c.to_string()))
                                                        .unwrap_or(Val::Null);
                                                }
                                            }
                                            (Val::Bytes(b), Val::Int(i)) => {
                                                if *i < 0 {
                                                    value = Val::Null;
                                                } else {
                                                    value = b
                                                        .get(*i as usize)
                                                        .map(|byte| Val::Int(*byte as i64))
                                                        .unwrap_or(Val::Null);
                                                }
                                            }
                                            _ => {
                                                return Err(VmError::runtime(format!(
                                                    "Cannot access dynamic index {:?} on {:?}",
                                                    index_val, value
                                                )));
                                            }
                                        }
                                    }
                                    crate::lang::ast::DeepPathPart::Append => {
                                        // Append is only valid for setting, not for reading
                                        // This shouldn't normally be reached during read operations
                                    }
                                }
                            }
                        }
                        Ok(value)
                    }
                    crate::lang::ast::Ref::Ns(ns_ref) => {
                        // Namespace reference - try to resolve as a qualified variable first
                        let ns_path = ns_ref
                            .ns
                            .0
                            .iter()
                            .map(|part| match part {
                                crate::lang::ast::NsPathPart::Sym(sym) => match sym {
                                    crate::lang::ast::Sym::String(s) => s.clone(),
                                },
                            })
                            .collect::<Vec<_>>()
                            .join("::");
                        if let Some(name) = &ns_ref.function_name {
                            let qualified_var = format!("::{}/{}", ns_path, name);
                            if let Ok(val) = self.lookup_qualified_variable(&qualified_var) {
                                return Ok(val);
                            }
                            // If not a variable, return as string reference (e.g., function ref)
                            Ok(Val::from(qualified_var))
                        } else {
                            let qualified_ns = format!("::{}", ns_path);
                            Ok(Val::from(qualified_ns))
                        }
                    }
                }
            }
            _ => Ok(Val::Null),
        }
    }

    /// Replace the names in a meta value with the values they name. The
    /// resolver has already rewritten each one to the qualified name of its
    /// definition, so this loads it the way compiled code loads that
    /// qualified name: a function or type constructor as a function ref,
    /// anything else as the namespace variable. The result does not depend on
    /// which namespace reads the meta.
    pub fn resolve_meta_refs(&mut self, val: &Val) -> VmResult<Val> {
        match val {
            // A name that fails to load leaves its own key as written, so
            // one bad entry doesn't fail every read of the meta (test
            // discovery reads `test` off every function's meta).
            Val::Map(map) => {
                let mut resolved =
                    ValIndexMap::with_capacity_and_hasher(map.len(), Default::default());
                for (key, value) in map.iter() {
                    let value = self
                        .resolve_meta_refs(value)
                        .unwrap_or_else(|_| value.clone());
                    resolved.insert(key.clone(), value);
                }
                Ok(Val::map(resolved))
            }
            Val::Vec(items) => Ok(Val::vec(
                items
                    .iter()
                    .map(|item| {
                        self.resolve_meta_refs(item)
                            .unwrap_or_else(|_| item.clone())
                    })
                    .collect(),
            )),
            Val::Box(boxed) => match boxed.as_any().downcast_ref::<crate::lang::ast::AstNode>() {
                Some(crate::lang::ast::AstNode(crate::lang::ast::Value::Ref(
                    crate::lang::ast::Ref::Ns(ns_ref),
                ))) if ns_ref.function_name.is_some() => {
                    let qualified = format!(
                        "{}/{}",
                        ns_ref.ns,
                        ns_ref.function_name.as_deref().unwrap_or_default()
                    );
                    self.ready_to_look_up(&qualified);
                    // A unit enum variant (`::ns/Enum.Variant` with no
                    // payload) reads as its value, as it does in code.
                    let variant = ns_ref
                        .function_name
                        .as_deref()
                        .is_some_and(|name| name.contains('.'));
                    if variant
                        && self
                            .function_mapping
                            .contains_key(&format!("{}/0", qualified))
                    {
                        self.call_function_bypassing_unified_lookup(&qualified, &[])
                    } else if self.function_mapping.contains_key(&qualified)
                        || self.core_functions.contains_key(&qualified)
                    {
                        Ok(crate::lang::runtime::function_ref::function_ref(qualified))
                    } else if let Some(value) = self.lookup_qualified_variable_immutable(&qualified)
                    {
                        Ok(value)
                    } else if qualified.rsplit_once('/').is_some_and(|(ns, _)| {
                        self.namespace_variables
                            .contains_key(&format!("::{}", ns.trim_start_matches("::")))
                    }) {
                        self.lookup_variable(&qualified)
                    } else {
                        // Its namespace hasn't run yet. Evaluating the
                        // initializer here would run it a second time when
                        // the namespace does, so the name stays as written.
                        Err(VmError::runtime(format!(
                            "'{}' has no value yet: its namespace hasn't run",
                            qualified
                        )))
                    }
                }
                Some(crate::lang::ast::AstNode(
                    value @ crate::lang::ast::Value::Ref(crate::lang::ast::Ref::Var(_)),
                )) => self.convert_ast_value_to_runtime_val(value),
                _ => Ok(val.clone()),
            },
            _ => Ok(val.clone()),
        }
    }

    fn collect_deep_path_parts(
        dp: &crate::lang::ast::DeepPath,
        out: &mut Vec<crate::lang::ast::DeepPathPart>,
    ) {
        match dp {
            crate::lang::ast::DeepPath::Key(k) => {
                out.push(crate::lang::ast::DeepPathPart::Key(k.clone()))
            }
            crate::lang::ast::DeepPath::Index(i) => {
                out.push(crate::lang::ast::DeepPathPart::Index(*i))
            }
            crate::lang::ast::DeepPath::DynamicIndex(var) => {
                out.push(crate::lang::ast::DeepPathPart::DynamicIndex(var.clone()))
            }
            crate::lang::ast::DeepPath::Append => out.push(crate::lang::ast::DeepPathPart::Append),
            crate::lang::ast::DeepPath::Chain(a, b) => {
                Self::collect_deep_path_parts(a, out);
                Self::collect_deep_path_parts(b, out);
            }
        }
    }

    /// Get access to the namespace registry for VM-aware hotlib functions
    pub fn get_namespace_registry(&self) -> &crate::lang::bytecode::NamespaceRegistry {
        &self.program.namespaces
    }

    /// Get a snapshot of variables mirrored in the current namespace (for VM-aware libs)
    pub fn get_current_namespace_locals(&self) -> Option<&indexmap::IndexMap<String, Val>> {
        self.namespace_variables
            .get(&self.current_namespace)
            .map(Arc::as_ref)
    }

    /// Ensure a namespace has a ns variable pointing to itself
    pub(crate) fn ensure_namespace_has_ns_variable(
        &mut self,
        namespace_name: &str,
    ) -> VmResult<()> {
        // Check if the namespace already has a ns variable
        if let Some(namespace_vars) = self.namespace_variables.get(namespace_name)
            && namespace_vars.contains_key("ns")
        {
            // Already has ns variable, nothing to do
            return Ok(());
        }

        // Create a NamespaceRef for this namespace
        let namespace_ref = crate::lang::refs::NamespaceRef::new(namespace_name.to_string());
        let ns_value = Val::Box(Box::new(namespace_ref));

        // Store the ns variable in this namespace
        self.insert_namespace_var(namespace_name, "ns".to_string(), ns_value);

        Ok(())
    }

    /// Execute a parallel flow with TRUE parallel execution of thunks by dependency level
    fn execute_parallel_flow(&mut self, parallel_ctx: ParallelFlowContext) -> VmResult<()> {
        // Parallel branches run on fresh VMs, outside a predicate's guard.
        if self.in_constraint_predicate() {
            return Err(VmError::runtime(
                "A `where` predicate can't use a parallel flow".to_string(),
            ));
        }
        use parking_lot::Mutex;

        let ParallelFlowContext {
            deferred_thunks,
            dependency_levels,
            metadata_captured,
        } = parallel_ctx;
        // Without its levels the flow would run no binding at all.
        if !metadata_captured && !deferred_thunks.is_empty() {
            return Err(VmError::runtime(
                "Parallel flow is missing its dependency levels".to_string(),
            ));
        }
        // The bindings in source order: the order the flow collects them
        // in, whichever level each one ran at.
        let mut seen_names = AHashSet::with_capacity(deferred_thunks.len());
        let source_order: Vec<String> = deferred_thunks
            .iter()
            .filter(|t| seen_names.insert(t.var_name.as_str()))
            .map(|t| t.var_name.clone())
            .collect();

        tracing::trace!(
            "VM: execute_parallel_flow starting with {} thunks across {} levels",
            deferred_thunks.len(),
            dependency_levels.len()
        );

        // Build a map of var_name -> thunk for quick lookup
        let thunk_map: AHashMap<String, Val> = deferred_thunks
            .into_iter()
            .map(|t| (t.var_name, t.thunk))
            .collect();

        let shared_failure_state = Arc::clone(&self.failure_state);
        let shared_cancellation_state = Arc::clone(&self.cancellation_state);
        let host_context = Arc::new(self.host_context_snapshot());
        // Resource authority lives on the executing thread, not on the VM.
        // Snapshot the effective registry (including an empty bundle registry)
        // before spawning so branches cannot fall back to host resources.
        let resource_registry = crate::lang::hot::resource::get_registry();
        let tool_registry = crate::lang::hot::internal_mcp::get_registry();
        let skill_registry = crate::lang::hot::internal_skill::get_registry();
        let test_harness = crate::lang::hot::test::current_harness();

        // Correlation ids for worker-thread logs. Parallel branches run user
        // code on detached threads, so without these a branch failure in a
        // shared worker log cannot be tied back to the run that caused it.
        let log_run_id = self
            .execution_context
            .as_ref()
            .map(|ctx| ctx.run_id.to_string())
            .unwrap_or_default();
        let log_env_id = self
            .execution_context
            .as_ref()
            .and_then(|ctx| ctx.env_id)
            .map(|id| id.to_string())
            .unwrap_or_default();

        // Track computed variables from previous levels to pass to task VMs
        let mut computed_vars: IndexMap<String, Val> = IndexMap::new();

        // Execute each dependency level in sequence, but variables within a level in parallel
        for (level_idx, level_vars) in dependency_levels.iter().enumerate() {
            if level_vars.is_empty() {
                continue;
            }

            tracing::trace!(
                "VM: Executing dependency level {} with {} variables: [{}]",
                level_idx,
                level_vars.len(),
                level_vars.join(", ")
            );

            // Collect thunks for this level that need execution
            let level_thunks: Vec<(String, Val)> = level_vars
                .iter()
                .filter_map(|var_name| {
                    thunk_map
                        .get(var_name)
                        .map(|thunk| (var_name.clone(), thunk.clone()))
                })
                .collect();

            if level_thunks.is_empty() {
                tracing::trace!(
                    "VM: No thunks to execute at level {} (variables from outer scope)",
                    level_idx
                );
                continue;
            }

            // If only one variable, execute sequentially (no thread overhead)
            if level_thunks.len() == 1 {
                let (var_name, thunk) = &level_thunks[0];
                tracing::trace!(
                    "VM: Single thunk at level {}, executing sequentially: '{}'",
                    level_idx,
                    var_name
                );

                // Push a temporary scope with computed_vars so thunks can find
                // variables from previous levels (shadowing outer scope variables)
                let mut temp_scope =
                    LexicalScope::new(ScopeType::Flow, Some(self.scope_stack.len()));
                for (name, val) in &computed_vars {
                    temp_scope.variables.insert(name.clone(), val.clone());
                    tracing::trace!(
                        "VM: Added computed_var '{}' = {:?} to temp_scope for parallel execution",
                        name,
                        val
                    );
                }
                tracing::trace!(
                    "VM: Pushed temp_scope with {} vars, scope_stack now has {} scopes",
                    temp_scope.variables.len(),
                    self.scope_stack.len() + 1
                );
                self.scope_stack.push(temp_scope);

                let result = self.execute_thunk(thunk);

                // Pop the temporary scope, whether or not the thunk failed
                self.scope_stack.pop();
                let result = result?;

                self.store_variable(var_name, result.clone())?;

                // Track computed var for subsequent levels
                computed_vars.insert(var_name.clone(), result);
                continue;
            }

            // Multiple thunks - execute in TRUE parallel using thread pool pattern
            tracing::trace!(
                "VM: TRUE parallel execution of {} thunks using up to {} threads",
                level_thunks.len(),
                self.get_thread_count()
            );

            // Task VMs have none of this call's frames, so each branch takes
            // the parameters and locals it uses from here.
            let level_thunks: Vec<(String, Val)> = level_thunks
                .into_iter()
                .map(|(name, thunk)| (name, self.with_captures_resolved(&thunk)))
                .collect();

            // What each branch's VM starts with, the variables computed at
            // previous levels included.
            let mut fork = self.fork(Arc::clone(&host_context))?;
            fork.define(&computed_vars);
            let fork = Arc::new(fork);

            // Prepare results storage - use AHashMap to preserve var names for ordered retrieval
            let results_mutex: Arc<Mutex<AHashMap<String, Val>>> =
                Arc::new(Mutex::new(AHashMap::with_capacity(level_thunks.len())));
            let error_mutex: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));

            // Keep track of definition order for this level
            let level_var_order: Vec<String> =
                level_thunks.iter().map(|(name, _)| name.clone()).collect();

            // Capture Tokio runtime handle so spawned threads can use async functions
            // (e.g. ::hot::box/run uses Handle::current().block_on())
            let tokio_handle = tokio::runtime::Handle::try_current().ok();

            // Cap the number of concurrent OS threads to the VM's
            // `thread_count` rather than using one thread per thunk. A level
            // with hundreds/thousands of variables would otherwise fan out to
            // that many threads, starving the host.
            // Workers pull thunks from a shared queue and each worker also bails
            // out of pulling new work once another branch has failed, propagating
            // cancellation/halt without finishing the rest of the level.
            let total_thunks = level_thunks.len();
            let worker_count = self.get_thread_count().min(total_thunks);
            let work_queue: Arc<Mutex<std::collections::VecDeque<(String, Val)>>> =
                Arc::new(Mutex::new(level_thunks.into_iter().collect()));

            let mut join_handles = Vec::with_capacity(worker_count);

            for _ in 0..worker_count {
                let work_queue = work_queue.clone();
                let fork = Arc::clone(&fork);
                let resource_registry_worker = resource_registry.clone();
                let tool_registry_worker = tool_registry.clone();
                let skill_registry_worker = skill_registry.clone();
                let test_harness_worker = test_harness.clone();
                let results_clone = results_mutex.clone();
                let error_clone = error_mutex.clone();
                let failure_state_worker = shared_failure_state.clone();
                let cancellation_state_worker = shared_cancellation_state.clone();
                let tokio_handle_clone = tokio_handle.clone();
                let run_slot = crate::run_slots::current_run_slot();
                let blocking_pool = crate::lang::hot::native_io::blocking_pool();
                let log_run_id = log_run_id.clone();
                let log_env_id = log_env_id.clone();

                let spawn_result = super::branch_threads::spawn(move || {
                    // Enter Tokio runtime context so async functions (e.g.
                    // ::hot::box/run) work on spawned threads.
                    let _tokio_guard = tokio_handle_clone.as_ref().map(|h| h.enter());
                    let _run_slot_scope = crate::run_slots::enter_run_slot(run_slot);
                    let _blocking_pool_scope =
                        blocking_pool.map(crate::lang::hot::native_io::BlockingPoolScope::enter);
                    let _resource_guard = crate::lang::hot::resource::ThreadRegistryGuard::install(
                        resource_registry_worker,
                    );
                    let _tool_scope = crate::lang::hot::internal_mcp::ThreadRegistryGuard::install(
                        tool_registry_worker,
                    );
                    let _skill_scope =
                        crate::lang::hot::internal_skill::ThreadRegistryGuard::install(
                            skill_registry_worker,
                        );
                    let _test_harness = crate::lang::hot::test::ThreadHarnessGuard::install_some(
                        test_harness_worker,
                    );

                    loop {
                        // Stop claiming new work once any branch has failed or
                        // cancelled, so the remaining thunks at this level are
                        // not started.
                        if failure_state_worker.is_set() || cancellation_state_worker.is_set() {
                            break;
                        }

                        let (var_name, thunk) = match work_queue.lock().pop_front() {
                            Some(item) => item,
                            None => break,
                        };

                        // A halt is this branch's own until the branch ends
                        // with it: what one branch contains, no other sees.
                        let branch_failure_state = VmFailureState::of_branch(&failure_state_worker);
                        let branch_cancellation_state =
                            VmCancellationState::of_branch(&cancellation_state_worker);
                        let var_name_for_label = var_name.clone();
                        // Wrap user-code execution in run_user_code so a panic
                        // from user-supplied Hot code becomes a structured
                        // UserCodePanic recorded in the shared error slot,
                        // rather than killing the worker process. Shared mutexes
                        // use parking_lot (no poisoning) so a panic never leaves
                        // them in an unusable state.
                        let label = format!("parallel-branch:{}", var_name_for_label);
                        let panic_result = crate::lang::user_code::run_user_code(&label, || {
                            tracing::trace!(
                                "VM: Worker starting TRUE execution of thunk for '{}' in namespace '{}'",
                                var_name,
                                fork.current_namespace
                            );

                            // Create a new VM for this thunk
                            let mut task_vm = fork.vm();

                            task_vm.failure_state = Arc::clone(&branch_failure_state);
                            task_vm.cancellation_state = Arc::clone(&branch_cancellation_state);

                            // Execute the thunk
                            match task_vm.execute_thunk(&thunk) {
                                Ok(result) => {
                                    tracing::trace!(
                                        "VM: Worker completed thunk for '{}' = {:?}",
                                        var_name,
                                        result
                                    );
                                    results_clone.lock().insert(var_name, result);
                                }
                                Err(err) => {
                                    // User-code failure (fail(), Result.Err, type errors,
                                    // ...) — the worker itself is healthy, so log at warn.
                                    // ERROR is reserved for VM-internal panics below.
                                    tracing::warn!(
                                        run_id = %log_run_id,
                                        env_id = %log_env_id,
                                        "VM: Worker failed executing thunk for '{}': {}",
                                        var_name,
                                        err
                                    );
                                    let mut error = error_clone.lock();
                                    if error.is_none() {
                                        *error = Some(format!(
                                            "Parallel execution of '{}' failed: {}",
                                            var_name, err
                                        ));
                                    }
                                }
                            }
                        });

                        branch_failure_state.publish();
                        branch_cancellation_state.publish();

                        // If user code panicked, surface the structured info as
                        // the branch's error (without re-panicking the thread).
                        if let Err(panic) = panic_result {
                            // Also user code (run_user_code boundary), so warn — a
                            // panic escaping that boundary is caught at join below
                            // and logged at error as a genuine VM bug.
                            tracing::warn!(
                                run_id = %log_run_id,
                                env_id = %log_env_id,
                                "VM: Parallel branch '{}' panicked: {}",
                                var_name_for_label,
                                panic.summary()
                            );
                            super::branch_threads::end_with_branch();
                            let mut error = error_clone.lock();
                            if error.is_none() {
                                *error = Some(format!(
                                    "Parallel execution of '{}' panicked: {}",
                                    var_name_for_label, panic
                                ));
                            }
                            // The panic may have left this thread's own state
                            // half-changed. The flow fails now, so branches
                            // that no other worker takes need not run.
                            break;
                        }
                    }
                });

                match spawn_result {
                    Ok(handle) => join_handles.push(handle),
                    Err(e) => {
                        tracing::error!("VM: Failed to spawn parallel worker: {}", e);
                        let mut error = error_mutex.lock();
                        if error.is_none() {
                            *error = Some(format!("Failed to spawn parallel worker: {}", e));
                        }
                    }
                }
            }

            // Wait for all threads in this level to complete. Because the
            // closure no longer panics on user-code panics (they're captured
            // into error_mutex above), a JoinError here indicates a real bug
            // in the VM itself — surface it but don't crash.
            for handle in join_handles {
                if let Err(e) = handle.join() {
                    let panic_msg = if let Some(s) = e.downcast_ref::<String>() {
                        s.clone()
                    } else if let Some(s) = e.downcast_ref::<&str>() {
                        s.to_string()
                    } else {
                        format!("{:?}", e)
                    };
                    tracing::error!(
                        "VM: Thread panicked outside user-code boundary: {}",
                        panic_msg
                    );
                    return Err(VmError::runtime(format!(
                        "Parallel execution thread panicked: {}",
                        panic_msg
                    )));
                }
            }

            // Check for VM failure first (from fail() call)
            if let Some(failure) = self.get_failure() {
                return Err(VmError::runtime(format!(
                    "Parallel execution failed: {}",
                    failure.msg
                )));
            }

            // Then for a cancel() call, which ends the run as one outside a
            // flow does.
            if let Some(cancellation) = self.get_cancellation() {
                return Err(VmError::runtime(cancellation.msg));
            }

            // Check for errors
            if let Some(error_msg) = error_mutex.lock().as_ref() {
                return Err(VmError::runtime(error_msg.clone()));
            }

            // Merge results from this level into main VM in definition order
            let level_results = results_mutex.lock();
            for var_name in &level_var_order {
                if let Some(result) = level_results.get(var_name) {
                    self.store_variable(var_name, result.clone())?;

                    // Track computed var for subsequent levels
                    computed_vars.insert(var_name.clone(), result.clone());
                }
            }

            tracing::trace!(
                "VM: Completed TRUE parallel execution of dependency level {} ({} variables)",
                level_idx,
                level_vars.len()
            );
        }

        if let Some(flow_context) = self.flow_contexts.last_mut() {
            for var_name in &source_order {
                if let Some(result) = computed_vars.get(var_name) {
                    flow_context
                        .flow_variable_refs
                        .push((var_name.clone(), result.clone()));
                }
            }
        }

        tracing::trace!("VM: execute_parallel_flow completed with TRUE parallel execution");
        Ok(())
    }

    /// Execute a thunk (zero-arg lambda) and return its result
    fn execute_thunk(&mut self, thunk: &Val) -> VmResult<Val> {
        // Execute the thunk (zero-arg lambda) directly
        // execute_lambda handles extracting LambdaInfo from the Val
        self.execute_lambda(thunk, &[])
    }

    /// Store a variable in the current scope or namespace registry
    fn store_variable(&mut self, name: &str, value: Val) -> VmResult<()> {
        tracing::trace!(
            "store_variable called - name='{}', scope_stack.len()={}, current_namespace='{}'",
            name,
            self.scope_stack.len(),
            self.current_namespace
        );
        // If we're at the top level (only one scope - the global namespace scope),
        // store in the namespace registry. Otherwise, store in lexical scope.
        self.current_namespace.contains("type-extensions");
        if self.scope_stack.is_empty() {
            // Extremely defensive: if no scope exists, treat as top-level namespace storage
            tracing::trace!(
                "VM: No scope available; storing '{}' in namespace '{}' as fallback",
                name,
                self.current_namespace
            );
            let ns = self.current_namespace.clone();
            self.insert_namespace_var(&ns, name.to_string(), value);
            Ok(())
        } else if self.scope_stack.len() == 1 {
            // Top-level namespace variable - store in global namespace registry
            tracing::trace!(
                "VM: Storing namespace variable '{}' in namespace '{}'",
                name,
                self.current_namespace
            );
            let ns = self.current_namespace.clone();
            self.insert_namespace_var(&ns, name.to_string(), value);
            Ok(())
        } else {
            // Lexical scope variable (function parameter, local variable).
            // A renamed local declaration (`@owner` function or type) belongs
            // to the enclosing call frame so it survives `cond`/`match` arm
            // `ExitScope`, matching `local_names::Renamer::branch`.
            tracing::trace!("VM: Storing lexical variable '{}' in scope", name);
            let target_idx = if crate::lang::compiler::local_names::is_local_name(name) {
                self.scope_stack.iter().rposition(|scope| scope.call)
            } else {
                None
            };
            // The call's record of its declarations takes it too, for the
            // closures made before it.
            if let Some(idx) = target_idx
                && self.scope_stack[idx].owns_family
                && let Some(family) = &self.scope_stack[idx].family
            {
                Self::declare_in_family(family, name, &value);
            }
            let target_scope = match target_idx {
                Some(idx) => self.scope_stack.get_mut(idx),
                None => self.scope_stack.last_mut(),
            };
            if let Some(scope) = target_scope {
                // A local stays in its scope. It is never written to the
                // namespace, where other functions would see it.
                scope.bind(name.to_string(), value);
                Ok(())
            } else {
                Err(VmError::runtime(
                    "No scope available for variable storage".to_string(),
                ))
            }
        }
    }

    /// Look up a variable at a specific depth
    pub(crate) fn lookup_variable_at_depth(&self, name: &str, _depth: usize) -> Option<Val> {
        // For now, just look up in current scope
        if let Some(scope) = self.scope_stack.last() {
            scope.held(name)?.ok().cloned()
        } else {
            None
        }
    }

    /// Get the destination register of an instruction if it produces a value
    fn get_instruction_dest(&self, instruction: &Instruction) -> Option<RegisterId> {
        match instruction {
            Instruction::LoadConst { dest, .. }
            | Instruction::CheckConstraint { dest, .. }
            | Instruction::Move { dest, .. }
            | Instruction::LoadFunctionRef { dest, .. }
            | Instruction::LoadTypeRef { dest, .. }
            | Instruction::EndFlow { dest, .. }
            | Instruction::Pipe { dest, .. }
            | Instruction::DefineFunction { dest, .. }
            | Instruction::Add { dest, .. }
            | Instruction::Sub { dest, .. }
            | Instruction::Mul { dest, .. }
            | Instruction::Eq { dest, .. }
            | Instruction::StrEndsWith { dest, .. }
            | Instruction::StrStartsWith { dest, .. }
            | Instruction::Gt { dest, .. }
            | Instruction::Lt { dest, .. }
            | Instruction::Call { dest, .. }
            | Instruction::CallLambda { dest, .. }
            | Instruction::CallWithSpread { dest, .. }
            | Instruction::CallNative { dest, .. }
            | Instruction::CallUserFunction { dest, .. }
            | Instruction::TemplateInterpolate { dest, .. }
            | Instruction::DotAccess { dest, .. }
            | Instruction::DotAccessOrDefault { dest, .. }
            | Instruction::DynamicDotAccess { dest, .. }
            | Instruction::GetTypePath { dest, .. }
            | Instruction::CallLibBuiltin { dest, .. }
            | Instruction::ExtractInnerVal { dest, .. }
            | Instruction::ConstructTyped { dest, .. }
            | Instruction::IsType { dest, .. }
            | Instruction::EnsureResult { dest, .. }
            | Instruction::ConsumeResult { dest, .. }
            | Instruction::MakeVec { dest, .. }
            | Instruction::MakeMap { dest, .. }
            | Instruction::MakeVecWithSpread { dest, .. }
            | Instruction::MergeMaps { dest, .. }
            | Instruction::LoadVar { dest, .. }
            | Instruction::LoadVarOrDefault { dest, .. }
            | Instruction::LoadGlobal { dest, .. }
            | Instruction::LoadScoped { dest, .. }
            | Instruction::CaptureVar { dest, .. }
            | Instruction::WrapOk { dest, .. } => Some(*dest),
            Instruction::DotSet { object, .. } | Instruction::DynamicDotSet { object, .. } => {
                Some(*object)
            }
            Instruction::VecAppend { vec, .. } => Some(*vec),
            Instruction::SetElement { collection, .. } => Some(*collection),
            _ => None,
        }
    }

    /// Set the VM failure state (thread-safe, first failure wins)
    /// Returns true if this was the first failure, false if already failed
    pub fn set_failure(&self, msg: String, data: Val) -> bool {
        self.set_failure_state(msg, data, false, false)
    }

    /// Record a plain `VmError` halt raised inside a JIT'd frame. Same
    /// first-failure-wins semantics as `set_failure`, but marks the entry so
    /// the JIT boundary re-raises the message without the Result prefix.
    pub(crate) fn set_failure_plain_vm_error(&self, msg: String, data: Val) -> bool {
        self.set_failure_state(msg, data, true, false)
    }

    /// Record the halt of a consumed `Result.Err`.
    fn set_consumed_failure(&self, msg: String, data: Val) -> bool {
        self.set_failure_state(msg, data, false, true)
    }

    fn set_failure_state(
        &self,
        msg: String,
        data: Val,
        plain_vm_error: bool,
        consumed: bool,
    ) -> bool {
        let first = self.failure_state.set(FailureState {
            msg,
            data,
            plain_vm_error,
            consumed,
        });
        tracing::trace!("VM: Failure recorded (first: {})", first);
        first
    }

    /// Check if the VM has failed, or a `parallel` flow it runs a branch of
    pub fn has_failed(&self) -> bool {
        self.failure_state.is_set()
    }

    /// Whether a `parallel` flow this VM runs a branch of has failed or was
    /// cancelled, by another branch: a halt that ends this branch too, and
    /// that nothing in it can contain.
    pub(crate) fn flow_has_halted(&self) -> bool {
        self.failure_state.is_set_by_flow() || self.cancellation_state.is_set_by_flow()
    }

    /// How many levels of parallel work this VM is inside: 0 for a run's own
    /// VM, and one more for each `parallel` branch or `pmap` worker above it.
    pub(crate) fn parallel_depth(&self) -> usize {
        self.parallel_depth
    }

    /// How many user-function calls are running, the current one included
    /// (see `execute_user_function`).
    /// The depths a VM started for one branch of this VM's parallel work (a
    /// `parallel` flow's branch, a `pmap` worker) begins at: one parallel
    /// level deeper, and this VM's call depth. Refused past
    /// [`max_parallel_depth`].
    pub(crate) fn parallel_branch_depths(&self) -> VmResult<(usize, usize)> {
        let max_parallel = max_parallel_depth();
        if self.parallel_depth >= max_parallel {
            return Err(VmError::runtime(format!(
                "Parallel flows are nested too deeply ({} levels, max {}). \
                 This usually indicates a function that calls itself from inside a \
                 parallel flow or `pmap` without reaching its base case. \
                 Raise HOT_MAX_PARALLEL_DEPTH if your workload genuinely nests deeper.",
                self.parallel_depth, max_parallel
            )));
        }
        Ok((self.parallel_depth + 1, self.user_function_depth))
    }

    /// Start this branch VM at the depths [`Self::parallel_branch_depths`]
    /// gave its parent.
    pub(crate) fn inherit_parallel_depths(&mut self, parallel_depth: usize, call_depth: usize) {
        self.parallel_depth = parallel_depth;
        self.user_function_depth = call_depth;
    }

    pub(crate) fn user_function_depth(&self) -> usize {
        self.user_function_depth
    }

    /// After a JIT-compiled frame returns, surface a halt it raised. JIT
    /// helpers cannot unwind; they report halts by setting the failure (or
    /// cancellation) state and aborting the frame with an Err value. The
    /// interpreter would have propagated Err(VmError) through every caller,
    /// so callers of JIT entry points invoke this right after a compiled
    /// call returns: a halt that appeared during the call converts into the
    /// same VmError the interpreter raises, unwinding the calling frame too.
    fn propagate_jit_halt(&self, was_halted_before: bool) -> VmResult<()> {
        if was_halted_before {
            return Ok(());
        }
        if self.has_failed() {
            let failure = self.get_failure();
            // The same message the interpreter raises: a consumed Err reads
            // `Result error: <message>`, `fail()` its message alone.
            let msg = match &failure {
                Some(f) if f.plain_vm_error => {
                    // Plain helper failures are only the JIT's transport for
                    // an ordinary VmError, re-raised verbatim; once it is
                    // reconstructed as one, clear that transport state.
                    let msg = f.msg.clone();
                    self.reset_failure_state();
                    msg
                }
                Some(f) => f.halt_message(),
                None => "halted".to_string(),
            };
            return Err(VmError::runtime_with_ip(msg, self.instruction_pointer));
        }
        if self.has_cancelled() {
            let msg = self
                .get_cancellation()
                .map(|c| c.msg)
                .unwrap_or_else(|| "cancelled".to_string());
            return Err(VmError::runtime_with_ip(msg, self.instruction_pointer));
        }
        Ok(())
    }

    /// Get the failure state if failed
    pub fn get_failure(&self) -> Option<FailureState> {
        self.failure_state.get()
    }

    /// Clear this VM's own failure (used between test runs to prevent state leakage)
    pub fn reset_failure_state(&self) {
        self.failure_state.reset();
    }

    pub fn current_origin(&self) -> Val {
        let call_ctx = self.call_stack.last();
        let call_name = call_ctx
            .and_then(|ctx| self.program.functions.get(ctx.function as usize))
            .map(|function| Val::from(function.name.as_str()));
        crate::val!({
            "function": call_name
                .clone()
                .unwrap_or_else(|| {
                    self.current_debug_function_name()
                        .map(Val::from)
                        .unwrap_or(Val::Null)
                }),
            "static_scope": call_name.unwrap_or(Val::Null),
            "call_id": call_ctx
                .map(|ctx| {
                    // A call that is only counted has no record either way.
                    let id = if ctx.call_id.is_nil() { Uuid::now_v7() } else { ctx.call_id };
                    Val::from(id.to_string())
                })
                .unwrap_or(Val::Null),
            "call_depth": call_ctx
                .map(|ctx| Val::from(ctx.call_depth as i64))
                .unwrap_or(Val::Null),
            "instruction_pointer": self.instruction_pointer as i64,
        })
    }

    /// Set the VM cancellation state (thread-safe, first cancellation wins)
    /// Returns true if this was the first cancellation, false if already cancelled
    pub fn set_cancellation(&self, msg: String, data: Val) -> bool {
        let first = self.cancellation_state.set(CancellationState { msg, data });
        tracing::trace!("VM: Cancellation recorded (first: {})", first);
        first
    }

    /// Clear this VM's own cancellation (used between test runs to prevent state leakage)
    pub fn reset_cancellation_state(&self) {
        self.cancellation_state.reset();
    }

    /// Check if the VM has been cancelled, or a `parallel` flow it runs a branch of
    pub fn has_cancelled(&self) -> bool {
        self.cancellation_state.is_set()
    }

    /// Get the cancellation state if cancelled
    pub fn get_cancellation(&self) -> Option<CancellationState> {
        self.cancellation_state.get()
    }

    /// Reset VM state for clean execution (useful between test runs)
    pub fn reset_state(&mut self) {
        self.constraint = None;
        self.moved_read.borrow_mut().take();
        // Clear accumulated namespace variables (but keep core ones)
        self.namespace_variables = Arc::new(indexmap::IndexMap::new());

        // Clear namespace registry
        self.namespace_registry.clear();

        // Reset scope stack to just the global namespace scope
        self.scope_stack = vec![LexicalScope::root_namespace()];

        // Clear all registers to prevent accumulation, and shrink back to initial capacity
        self.register_base = 0;
        if self.registers.len() > self.initial_register_capacity {
            self.registers.truncate(self.initial_register_capacity);
        }
        for register in &mut self.registers {
            *register = Val::Null;
        }

        // Reset execution state
        self.instruction_pointer = 0;
        self.function_call_depth = 0;
        self.call_function_depth = 0;
        self.template_recursion_depth = 0;
        self.skip_until_branch_end = None;
        self.skip_remaining_cond_flow = None;

        // Clear flow contexts
        self.flow_contexts.clear();
        self.flow_frame_base = 0;

        // Dispatch cache is NOT cleared — it's valid across runs for the same program
        // (function mappings are immutable after compilation)

        // Clear context storage and secret keys
        self.context_storage.clear();
        self.secret_keys.clear();
        self.ctx_default_hashes.clear();

        // Reset current namespace
        self.current_namespace = "::hot::main".to_string();

        // Reset failure state
        self.failure_state.reset();

        // Reset cancellation state
        self.cancellation_state.reset();

        // Re-ensure the default namespace has a ns variable
        let _ = self.ensure_namespace_has_ns_variable("::hot::main");

        tracing::trace!("VM state reset for clean execution");
    }

    /// Store a variable at a specific depth
    fn store_variable_at_depth(&mut self, name: &str, value: Val, _depth: usize) -> VmResult<()> {
        // For now, just store in current scope
        self.store_variable(name, value)
    }

    /// Return true when a map uses Hot's tagged JSON wrapper representation.
    /// See [`crate::val::is_tagged_wrapper`].
    fn is_tagged_wrapper(&self, map: &ValIndexMap) -> bool {
        crate::val::is_tagged_wrapper(map)
    }

    /// Set a property of a value (supports both map keys and vector indices)
    pub(crate) fn set_property(
        &mut self,
        value: &mut Val,
        property: &str,
        new_value: Val,
    ) -> VmResult<()> {
        // Assignment is an ordinary Result-consumption boundary. Preserve an
        // Ok wrapper while updating its payload, but never allow assignment to
        // rewrite an Err payload before that error propagates.
        if value.is_err() {
            return self.propagate_assignment_result_err(value);
        }

        match value {
            Val::Map(map) => {
                if self.is_tagged_wrapper(map) {
                    let map = crate::val::make_mut(map);
                    if let Some(payload) = map.get_mut(&Val::from("$val")) {
                        self.set_property(payload, property, new_value)?;
                    } else {
                        let mut payload = Val::Null;
                        self.set_property(&mut payload, property, new_value)?;
                        map.insert(Val::from("$val"), payload);
                    }
                    // The update keeps the value's type, so it must keep the
                    // type's `where` constraints too.
                    let updated = std::mem::replace(value, Val::Null);
                    *value =
                        self.check_updated_record(updated, &[Val::from(property.to_string())])?;
                    return Ok(());
                }

                // Map assignment: set the property as a string key
                crate::val::make_mut(map).insert(Val::from(property.to_string()), new_value);
                Ok(())
            }
            Val::Vec(vec) => {
                // Vector assignment: try to parse property as index
                match property.parse::<usize>() {
                    Ok(index) => {
                        let vec = crate::val::make_mut(vec);
                        Self::set_vector_index(vec.to_mut(), index, new_value)
                    }
                    Err(_) => Err(VmError::runtime(format!(
                        "Cannot set property '{}' on vector - property must be a valid index",
                        property
                    ))),
                }
            }
            Val::Null => {
                // Convert null to map and set property
                let mut new_map = ValIndexMap::default();
                new_map.insert(Val::from(property.to_string()), new_value);
                *value = Val::map(new_map);
                Ok(())
            }
            _ => {
                let type_path = self.get_value_type_path(value);
                Err(VmError::runtime(format!(
                    "Cannot set property '{}' on value of type {}",
                    property, type_path
                )))
            }
        }
    }

    fn set_vector_index(vec: &mut Vec<Val>, index: usize, new_value: Val) -> VmResult<()> {
        if index >= vec.len() {
            let new_len = index.checked_add(1).ok_or_else(|| {
                VmError::runtime(format!("Vector index {} would overflow length", index))
            })?;
            if let Err(error) = crate::lang::runtime::limits::check_collection_size(
                "deep vector assignment",
                new_len,
            ) {
                return Err(VmError::runtime(error.to_string()));
            }
            let additional = new_len - vec.len();
            if let Err(error) = crate::lang::runtime::limits::try_reserve_vec(
                "deep vector assignment",
                vec,
                additional,
            ) {
                return Err(VmError::runtime(error.to_string()));
            }
            vec.resize(new_len, Val::Null);
        }
        vec[index] = new_value;
        Ok(())
    }

    /// Set a property selected by a runtime value. Tagged values always expose
    /// their payload, regardless of whether the runtime key is a string.
    pub(crate) fn set_dynamic_property(
        &mut self,
        value: &mut Val,
        property: &Val,
        new_value: Val,
    ) -> VmResult<()> {
        property.check_shape("map key").map_err(VmError::runtime)?;
        // A dynamic key cannot tell the compiler which collection to create,
        // so its parent must already exist (documented in vars-and-values).
        // Enforce that uniformly for every runtime key type — string keys
        // must not silently materialize a Map where an integer key errors.
        if matches!(value, Val::Null) {
            return Err(VmError::runtime(format!(
                "Cannot assign dynamic key {} on a missing or null parent - \
                 a dynamic segment's parent collection must already exist",
                self.value_to_string(property)
            )));
        }
        if let Val::Str(property_name) = property {
            return self.set_property(value, property_name, new_value);
        }
        if value.is_err() {
            return self.propagate_assignment_result_err(value);
        }

        match value {
            Val::Map(map) if self.is_tagged_wrapper(map) => {
                let Some(payload) = crate::val::make_mut(map).get_mut(&Val::from("$val")) else {
                    return Err(VmError::runtime(
                        "Cannot dynamically assign through a tagged unit value".to_string(),
                    ));
                };
                self.set_dynamic_property(payload, property, new_value)?;
                // The update keeps the value's type, so it must keep the
                // type's `where` constraints too.
                let updated = std::mem::replace(value, Val::Null);
                *value = self.check_updated_record(updated, std::slice::from_ref(property))?;
                Ok(())
            }
            Val::Map(map) => {
                crate::val::make_mut(map).insert(property.clone(), new_value);
                Ok(())
            }
            Val::Vec(vec) => match property {
                Val::Int(index) if *index < 0 => Err(VmError::runtime(format!(
                    "Vector index cannot be negative: {}",
                    index
                ))),
                Val::Int(index) => {
                    let index = usize::try_from(*index).map_err(|_| {
                        VmError::runtime(format!("Vector index {} is too large to address", index))
                    })?;
                    let vec = crate::val::make_mut(vec);
                    Self::set_vector_index(vec.to_mut(), index, new_value)
                }
                other => Err(VmError::runtime(format!(
                    "Vector index must be an integer, got {:?}",
                    other
                ))),
            },
            other => Err(VmError::runtime(format!(
                "Cannot set dynamic property on {:?}",
                other
            ))),
        }
    }

    /// Assignment always consumes a Result: return the propagation error
    /// instead of assuming the helper must fail and panicking the VM.
    fn propagate_assignment_result_err(&mut self, value: &Val) -> VmResult<()> {
        self.unwrap_result_if_ok(value).map(|_| ())
    }

    /// Access a property of a value (supports both map keys and vector indices)
    pub fn access_property(&mut self, value: &Val, property: &str) -> VmResult<Val> {
        // Recursive tagged-payload access obeys the same Result boundary as
        // top-level access. This prevents an Err nested in another wrapper
        // from being read through as an ordinary map.
        if value.is_err() {
            return self.unwrap_result_if_ok(value);
        }
        if let Some(payload) = value.unwrap_ok() {
            return self.access_property(payload, property);
        }

        match value {
            Val::Map(map) => {
                // Check if this is a function alias that needs to be resolved first
                if let Some(Val::Str(type_name)) = map.get(&Val::from("$type"))
                    && &**type_name == "::hot::type/FunctionAlias"
                    && let Some(Val::Str(target)) = map.get(&Val::from("$target"))
                {
                    // Try to resolve the function alias target as a qualified variable first
                    let qualified_target = if target.starts_with("::") {
                        target.to_string()
                    } else {
                        format!("::{}", target)
                    };
                    match self.lookup_qualified_variable_immutable(&qualified_target) {
                        Some(resolved_value) => {
                            return self.access_property(&resolved_value, property);
                        }
                        None => {
                            // If not found as a variable, it might be a function
                            // For now, return an error - this case should be handled differently
                            return Err(VmError::runtime(format!(
                                "Function alias target '{}' not found as variable",
                                qualified_target
                            )));
                        }
                    }
                }

                // Tagged values expose only their payload to source-level field
                // access. `$type` and `$val` are ordinary payload field names;
                // they never reveal or skip over the wrapper itself.
                if self.is_tagged_wrapper(map) {
                    return match map.get(&Val::from("$val")) {
                        Some(payload) => self.access_property(payload, property),
                        None => Ok(Val::Null),
                    };
                }

                // Map access: look up the property as a string key
                if let Some(prop_val) = map.get(&Val::from(property.to_string())) {
                    Ok(prop_val.clone())
                } else {
                    Ok(Val::Null)
                }
            }
            Val::Vec(vec) => {
                // Vector access: try to parse property as an index
                if let Ok(index) = property.parse::<usize>() {
                    if index < vec.len() {
                        Ok(vec[index].clone())
                    } else {
                        Ok(Val::Null) // Index out of bounds returns null
                    }
                } else {
                    // Property is not a valid index
                    Ok(Val::Null)
                }
            }
            Val::Str(s) => {
                // String access: try to parse property as an index for character access
                if let Ok(index) = property.parse::<usize>() {
                    // Index out of bounds returns null
                    Ok(s.chars()
                        .nth(index)
                        .map_or(Val::Null, |c| Val::from(c.to_string())))
                } else {
                    // Property is not a valid index
                    Ok(Val::Null)
                }
            }
            Val::Bytes(bytes) => {
                // Bytes access: try to parse property as an index
                if let Ok(index) = property.parse::<usize>() {
                    if index < bytes.len() {
                        Ok(Val::Int(bytes[index] as i64))
                    } else {
                        Ok(Val::Null) // Index out of bounds returns null
                    }
                } else {
                    // Property is not a valid index
                    Ok(Val::Null)
                }
            }
            Val::Null => {
                // Accessing properties on null returns null (like optional chaining)
                Ok(Val::Null)
            }
            Val::Box(boxed) => {
                // Check if this is a TypeRef (variant union type)
                if let Some(type_ref) = boxed.as_any().downcast_ref::<crate::lang::refs::TypeRef>()
                {
                    // Accessing a property on a TypeRef returns the variant value or constructor
                    if let Some(variant_type_ref) = type_ref.get_variant(property) {
                        if variant_type_ref.is_none() {
                            // Unit variant: return the constructed value directly
                            // {$type: "::namespace/Type.Variant"}
                            let full_type = format!("{}.{}", type_ref.name, property);
                            let mut result_map = ValIndexMap::default();
                            result_map.insert(Val::from("$type"), Val::from(full_type));
                            let enum_name = type_ref.name.clone();
                            return self.check_built_variant(&enum_name, Val::map(result_map));
                        } else {
                            // Type-reference variant: return a function reference to the constructor
                            let constructor_name = format!("{}.{}", type_ref.name, property);
                            let fn_ref =
                                crate::lang::runtime::function_ref::function_ref(constructor_name);
                            return Ok(fn_ref);
                        }
                    } else {
                        return Err(VmError::runtime(format!(
                            "Type '{}' does not have variant '{}'",
                            type_ref.name, property
                        )));
                    }
                }
                // Other boxed types don't support property access
                Ok(Val::Null)
            }
            _ => {
                // Other types don't support property access
                Ok(Val::Null)
            }
        }
    }

    /// Access the property a constant names: a Str for `value.name` and
    /// `value["name"]`, or an Int for `value[1]`.
    pub(crate) fn access_constant_property(&mut self, value: &Val, key: &Val) -> VmResult<Val> {
        let part = match key {
            Val::Str(name) => self.access_property(value, name),
            Val::Int(index) => self.access_index(value, *index),
            other => Err(VmError::runtime(format!(
                "A property must be a Str or an Int, got {other:?}"
            ))),
        }?;
        if is_moved_binding(&part) {
            self.note_moved_read(&key.to_string());
            self.check_moved_read()?;
        }
        Ok(part)
    }

    /// `value[1]`: the item at a position, or the value a Map has at the Int
    /// key `1`. Anything else reads as [`Self::access_property`] says.
    fn access_index(&mut self, value: &Val, index: i64) -> VmResult<Val> {
        match value {
            Val::Vec(items) => Ok(usize::try_from(index)
                .ok()
                .and_then(|index| items.get(index))
                .cloned()
                .unwrap_or(Val::Null)),
            Val::Map(map) => match crate::val::hot_tag(map) {
                None => Ok(map.get(&Val::Int(index)).cloned().unwrap_or(Val::Null)),
                Some(_) if value.is_err() => self.unwrap_result_if_ok(value),
                Some(_) if self.is_tagged_wrapper(map) => match map.get(&Val::from("$val")) {
                    Some(payload) => self.access_index(payload, index),
                    None => Ok(Val::Null),
                },
                Some(_) => self.access_property(value, &index.to_string()),
            },
            _ => self.access_property(value, &index.to_string()),
        }
    }

    /// Set the property a constant names (see
    /// [`Self::access_constant_property`]).
    pub(crate) fn set_constant_property(
        &mut self,
        value: &mut Val,
        key: &Val,
        new_value: Val,
    ) -> VmResult<()> {
        match key {
            Val::Str(name) => self.set_property(value, name, new_value),
            Val::Int(index) => self.set_index(value, *index, new_value),
            other => Err(VmError::runtime(format!(
                "A property must be a Str or an Int, got {other:?}"
            ))),
        }
    }

    /// `value[1] new`: write the item at a position, or the value a Map has at
    /// the Int key `1`.
    fn set_index(&mut self, value: &mut Val, index: i64, new_value: Val) -> VmResult<()> {
        if value.is_err() {
            return self.propagate_assignment_result_err(value);
        }
        match value {
            Val::Map(map) if self.is_tagged_wrapper(map) => {
                let map = crate::val::make_mut(map);
                if let Some(payload) = map.get_mut(&Val::from("$val")) {
                    self.set_index(payload, index, new_value)?;
                } else {
                    let mut payload = Val::Null;
                    self.set_index(&mut payload, index, new_value)?;
                    map.insert(Val::from("$val"), payload);
                }
                let updated = std::mem::replace(value, Val::Null);
                *value = self.check_updated_record(updated, &[Val::Int(index)])?;
                Ok(())
            }
            Val::Map(map) => {
                crate::val::make_mut(map).insert(Val::Int(index), new_value);
                Ok(())
            }
            Val::Null => {
                let mut map = ValIndexMap::default();
                map.insert(Val::Int(index), new_value);
                *value = Val::map(map);
                Ok(())
            }
            _ => self.set_property(value, &index.to_string(), new_value),
        }
    }

    /// Access a property selected by a runtime value. The interpreter and JIT
    /// both call this path so invalid keys and tagged payloads have identical
    /// behavior in both engines.
    pub(crate) fn access_dynamic_property(&mut self, value: &Val, property: &Val) -> VmResult<Val> {
        if let Val::Str(property_name) = property {
            return self.access_property(value, property_name);
        }
        if value.is_err() {
            return self.unwrap_result_if_ok(value);
        }
        if let Some(payload) = value.unwrap_ok() {
            return self.access_dynamic_property(payload, property);
        }

        match value {
            Val::Map(map) if self.is_tagged_wrapper(map) => match map.get(&Val::from("$val")) {
                Some(payload) => self.access_dynamic_property(payload, property),
                None => Ok(Val::Null),
            },
            Val::Map(map) => Ok(map.get(property).cloned().unwrap_or(Val::Null)),
            Val::Vec(vec) => match property {
                Val::Int(index) if *index < 0 => Ok(Val::Null),
                Val::Int(index) => Ok(vec.get(*index as usize).cloned().unwrap_or(Val::Null)),
                other => Err(VmError::runtime(format!(
                    "Vector index must be an integer, got {:?}",
                    other
                ))),
            },
            Val::Str(string) => match property {
                Val::Int(index) if *index < 0 => Ok(Val::Null),
                Val::Int(index) => Ok(string
                    .chars()
                    .nth(*index as usize)
                    .map(|character| Val::from(character.to_string()))
                    .unwrap_or(Val::Null)),
                other => Err(VmError::runtime(format!(
                    "String index must be an integer, got {:?}",
                    other
                ))),
            },
            Val::Bytes(bytes) => match property {
                Val::Int(index) if *index < 0 => Ok(Val::Null),
                Val::Int(index) => Ok(bytes
                    .get(*index as usize)
                    .map(|byte| Val::Int(*byte as i64))
                    .unwrap_or(Val::Null)),
                other => Err(VmError::runtime(format!(
                    "Bytes index must be an integer, got {:?}",
                    other
                ))),
            },
            other => Err(VmError::runtime(format!(
                "Cannot access property on {:?}",
                other
            ))),
        }
    }

    /// What the core function `short_name` answers for arguments its native
    /// refused, when compiled code called the native itself: hot-std's
    /// function, whose parameter check names the argument, or which takes
    /// what the native can't (a newtype's value unwraps at its parameter
    /// boundary). The interpreter's fast path gets there by falling through
    /// to that function. `Err` is a halt.
    pub(crate) fn core_native_refusal(
        &mut self,
        short_name: &str,
        args: &[Val],
        native_err: Val,
    ) -> VmResult<Val> {
        let Some(qualified) = self.lookup_core_function_name(short_name) else {
            return Ok(Val::err(native_err));
        };
        self.execute_function_call_by_name(&qualified, args)
    }

    /// Convert a hotlib `HotResult::Err` payload into a `VmResult` honoring
    /// fail/cancel halting semantics.
    ///
    /// - If the VM has entered fail or cancel state (i.e. `::hot::exec/fail`
    ///   or `::hot::exec/cancel` was just called), halt execution by
    ///   returning `Err(VmError)`. The state is left set so the top-level
    ///   run-loop sees `has_failed()`/`has_cancelled()` and avoids emitting
    ///   a duplicate `run:fail`/`run:cancel` event (the primitive already
    ///   emitted it). Runtime boundaries (`::hot::internal::exec/contain`,
    ///   tool dispatch) reset the state when they catch the halt.
    /// - Otherwise wrap the error as a `Result.Err` value so user code can
    ///   inspect it via `is-err`/`match`. This preserves the existing
    ///   contract for non-halting hotlib errors (e.g. parse errors, HTTP
    ///   non-2xx, etc.).
    fn dispatch_hotlib_err(&mut self, err: Val) -> VmResult<Val> {
        if self.has_failed() {
            let msg = self
                .get_failure()
                .map(|f| f.halt_message())
                .unwrap_or_else(|| match &err {
                    Val::Str(s) => (**s).to_owned(),
                    other => format!("{:?}", other),
                });
            return Err(VmError::runtime_with_ip(msg, self.instruction_pointer));
        }
        if self.has_cancelled() {
            let msg = self
                .get_cancellation()
                .map(|c| c.msg)
                .unwrap_or_else(|| match &err {
                    Val::Str(s) => (**s).to_owned(),
                    other => format!("{:?}", other),
                });
            return Err(VmError::runtime_with_ip(msg, self.instruction_pointer));
        }
        // Some natives (tcp/tls/http/...) return an already-wrapped
        // Result.Err as their error payload; wrapping again would nest
        // Err(Err(...)) and hide the message from is-err/err-value.
        if err.is_err() {
            return Ok(err);
        }
        Ok(Val::err(err))
    }

    /// Execute a call-lib instruction using the new enum-based hotlib system
    pub fn execute_call_lib(&mut self, function_name: &str, args: &[Val]) -> VmResult<Val> {
        let _native_scope = self.guard_native(function_name, args)?;
        tracing::trace!(
            "VM: execute_call_lib calling '{}' with {} args: {:?}",
            function_name,
            args.len(),
            args
        );
        // A `where` predicate may only call pure natives.
        self.check_constraint_native(function_name)?;

        // Get the hotlib map
        let hotlib_map = crate::lang::hot::get_hotlib_map();

        // Try to find the function with namespace fallback
        let lib_fn = hotlib_map.get(function_name).or_else(|| {
            // Try with namespace prefix if not already present
            let namespaced_name = if !function_name.starts_with("::") {
                if function_name.contains("/") {
                    // Function already has namespace like "hot::lang/namespaces"
                    format!("::{}", function_name)
                } else {
                    // Simple function name, add default namespace
                    format!("::hot::{}", function_name)
                }
            } else {
                function_name.to_string()
            };
            hotlib_map.get(&namespaced_name)
        });

        if let Some(lib_fn) = lib_fn {
            // NOTE: no Result auto-unwrap here. This is a runtime dispatch
            // layer also reached by Rust-side HOF loops (filter/map/...)
            // that legitimately hand raw Err elements to Result-aware
            // natives (is-err, err-value, ...). Compiled call sites prepare
            // their arguments before reaching this layer: the interpreter
            // Call handlers (main + lambda loops), the CallLibBuiltin
            // handler, and execute_call_lib_builtin all run
            // prepare_lib_call_args / unwrap_result_if_ok, where lazy
            // arguments arrive as thunks and are skipped.
            // Dispatch based on function type encoded in the enum
            let result = match lib_fn {
                crate::lang::hot::HotLibFn::LibFn(func) => {
                    // Regular function - call directly
                    func(args)
                }
                crate::lang::hot::HotLibFn::VmAwareFn(func)
                | crate::lang::hot::HotLibFn::VmAwareJitFn(func, _) => {
                    // VM-aware function - pass mutable reference to VM
                    func(self, args)
                }
            };

            match result {
                crate::lang::hot::r#type::HotResult::Ok(val) => {
                    tracing::trace!(
                        "VM: Hotlib function '{}' returned: {:?}",
                        function_name,
                        val
                    );
                    // An update keeps a typed value's type, so it must keep
                    // the type's constraints too.
                    return self.check_updated_value(function_name, args, val);
                }
                crate::lang::hot::r#type::HotResult::Err(err) => {
                    tracing::trace!("VM: Hotlib function '{}' failed: {:?}", function_name, err);
                    return self.dispatch_hotlib_err(err);
                }
            }
        }

        // call-lib should ONLY call hotlib functions, never compiled user functions
        // This ensures proper separation between hotlib and compiled function namespaces

        tracing::trace!(
            "VM: Unknown lib function '{}', returning null",
            function_name
        );
        Ok(Val::Null)
    }

    /// Execute function instructions in a separate context
    /// Returns either a final value or a tail call request
    fn execute_function_instructions(
        &mut self,
        instructions: &[Instruction],
        plan: &[u8],
        function_id: Option<FunctionId>,
    ) -> Result<FunctionExecutionResult, VmError> {
        // What each instruction may move (see `lang::moves`); none unless
        // the plan is for these instructions.
        let plan: &[u8] = if plan.len() == instructions.len() {
            plan
        } else {
            &[]
        };
        if instructions.is_empty() {
            return Ok(FunctionExecutionResult::Value(Val::Null));
        }

        // Execute function instructions
        tracing::trace!(
            "VM: execute_function_instructions called with {} instructions",
            instructions.len()
        );

        // Only show trace for test functions to reduce noise
        if instructions.len() == 1 {
            tracing::trace!("VM: Executing {} function instructions", instructions.len());
            for (i, instruction) in instructions.iter().enumerate() {
                tracing::trace!("VM: Instruction {}: {:?}", i, instruction);
                // Show what constant is being loaded
                if let Instruction::LoadConst { constant, .. } = instruction
                    && let Some(const_val) = self.program.constants.get(*constant as usize)
                {
                    tracing::trace!("VM: Loading constant {}: {:?}", constant, const_val);
                }
            }
        }

        // Save the current execution context
        let saved_instruction_pointer = self.instruction_pointer;

        // Execute each instruction in the function using a proper instruction pointer
        // This allows jump instructions to modify control flow
        let mut last_result = Val::Null;
        // Track base flow depth for this function to avoid cross-function mismatches
        let base_flow_depth = self.flow_contexts.len();

        // Detect fusible HOF pipelines once for this function body. Gated behind
        // the `jit.hof.fusion` kill switch; empty when disabled or none found.
        // Plans are memoized per FunctionId so repeated calls (including TCO
        // loop iterations) don't rescan the body.
        // Fusion runs its stages and their operations natively, so a body
        // whose namespace reaches another function by one of their names
        // runs as written.
        let fused_plans: std::rc::Rc<[crate::lang::runtime::jit_hof::PipelinePlan]> =
            if self.jit.config.hof_fusion_enabled()
                && !self.in_constraint_predicate()
                && !self
                    .native_core_shadows_ref()
                    .shadows_fusion(&self.current_namespace)
            {
                match function_id.and_then(|fid| self.hof_plan_cache.get(&fid)) {
                    Some(plans) => std::rc::Rc::clone(plans),
                    None => {
                        let program = self.program.clone();
                        let plans: std::rc::Rc<[crate::lang::runtime::jit_hof::PipelinePlan]> =
                            crate::lang::runtime::jit_hof::detect_pipelines(
                                instructions,
                                &program,
                                function_id.and_then(|fid| program.functions.get(fid as usize)),
                            )
                            .into();
                        if let Some(fid) = function_id {
                            self.hof_plan_cache.insert(fid, std::rc::Rc::clone(&plans));
                        }
                        plans
                    }
                }
            } else {
                std::rc::Rc::from([])
            };

        // Use a local instruction pointer for function execution
        let mut func_ip: usize = 0;

        while func_ip < instructions.len() {
            self.poll_execution_cancelled()?;
            let instruction = &instructions[func_ip];
            let moves = plan.get(func_ip).copied().unwrap_or(0);
            // Set instruction pointer for debugging
            self.instruction_pointer = func_ip;
            // A `where` predicate draws each instruction from its budget.
            self.charge_constraint_fuel()?;

            // Check if we're skipping instructions until we reach a specific CondBranchEnd
            // This is critical for TCO: we must not execute TailCall instructions in skipped branches
            // Track both branch_name and flow depth to prevent cross-flow interference
            if let Some((skip_branch_id, skip_flow_depth)) = self.skip_until_branch_end {
                let current_depth = self.flow_contexts.len();
                // Only skip if we're at the same flow depth
                if current_depth < skip_flow_depth {
                    // We've exited the flow that set the skip - clear it
                    self.skip_until_branch_end = None;
                } else if current_depth == skip_flow_depth {
                    match instruction {
                        Instruction::CondBranchEnd { branch_name, .. } => {
                            if *branch_name == skip_branch_id {
                                // We've reached the end of the branch we were skipping
                                tracing::trace!(
                                    "VM: [func] Reached end of skipped branch (id={})",
                                    branch_name
                                );
                                self.skip_until_branch_end = None;
                                // Continue to next instruction without executing this one
                                func_ip += 1;
                                continue;
                            }
                        }
                        _ => {
                            // Skip this instruction
                            func_ip += 1;
                            continue;
                        }
                    }
                }
                // If current_depth > skip_flow_depth, we're in a nested flow - don't skip
            }

            // Skip remaining cond/match branches (conditions + bodies) until EndFlow
            if let Some(nested_depth) = self.skip_remaining_cond_flow {
                match instruction {
                    Instruction::BeginFlow { .. } => {
                        self.skip_remaining_cond_flow = Some(nested_depth + 1);
                        func_ip += 1;
                        continue;
                    }
                    Instruction::EndFlow { .. } => {
                        if nested_depth > 0 {
                            self.skip_remaining_cond_flow = Some(nested_depth - 1);
                            func_ip += 1;
                            continue;
                        } else {
                            // Target EndFlow - stop skipping and execute it
                            self.skip_remaining_cond_flow = None;
                        }
                    }
                    _ => {
                        func_ip += 1;
                        continue;
                    }
                }
            }

            // Honor explicit function returns: stop executing further instructions
            if let Instruction::Return { value } = instruction {
                // Processing Return instruction
                tracing::trace!("VM: Processing Return instruction with register {}", value);
                // The frame ends here: its register gives the value up
                // rather than keep a second hold on what the caller gets.
                let dead = moves & flag::FIRST != 0;
                match self.consume_register(*value, dead) {
                    Ok(val) => {
                        last_result = val;
                        // Return value retrieved successfully
                        tracing::trace!(
                            "VM: Return value successfully retrieved: {:?}",
                            last_result
                        );
                    }
                    Err(e) => {
                        last_result = Val::Null;
                        // Failed to get return register
                        tracing::warn!("VM: Failed to get return register {}: {:?}", value, e);
                    }
                }
                // Restore instruction pointer before returning
                self.instruction_pointer = saved_instruction_pointer;
                return Ok(FunctionExecutionResult::Value(last_result));
            }

            // A failed parameter check returns its error, as ReturnIfErr does.
            if let Instruction::CheckParam {
                var_name,
                spec,
                mask,
                each,
            } = instruction
            {
                if let Some(error) = self.execute_check_param(*var_name, *spec, *mask, *each)? {
                    self.instruction_pointer = saved_instruction_pointer;
                    return Ok(FunctionExecutionResult::Value(error));
                }
                func_ip += 1;
                continue;
            }

            // Handle conditional error return: if the value is an error, return it immediately
            if let Instruction::ReturnIfErr { src } = instruction {
                let val = self.get_register(*src)?.clone();
                if val.is_err() {
                    // Value is an error - return it immediately
                    tracing::trace!("VM: ReturnIfErr - value is error, returning immediately");
                    self.instruction_pointer = saved_instruction_pointer;
                    return Ok(FunctionExecutionResult::Value(val));
                }
                // Not an error - continue to next instruction
                func_ip += 1;
                continue;
            }

            // Handle tail call optimization: signal to caller to restart with new args
            if let Instruction::TailCall {
                function_id,
                args_start,
                args_count,
            } = instruction
            {
                // Collect new argument values from registers
                let new_args = self.consume_registers(*args_start, *args_count as usize, moves)?;

                // The compiler only emits TailCall for a call it resolved to
                // the current function, but runtime args can still select a
                // same-arity sibling (e.g. an `(x: Vec)` overload passing a
                // Str element back to its own name). The TCO loop runs that
                // as a regular call. The args are prepared for the function
                // called and get its implicit arrows, as on any call.
                let function_id = self
                    .overload_for_args(*function_id, &new_args)?
                    .unwrap_or(*function_id);
                let new_args =
                    self.prepare_call_args(CallTarget::Function(function_id), new_args)?;
                let new_args = self.coerce_call_args(function_id, new_args)?;

                // Restore instruction pointer before returning tail call request
                self.instruction_pointer = saved_instruction_pointer;
                return Ok(FunctionExecutionResult::TailCall {
                    function_id,
                    args: new_args,
                });
            }

            // Honor skip-until-branch-end semantics inside function execution
            // Track both branch_name and flow depth to prevent cross-flow interference
            if let Some((skip_branch, skip_depth)) = &self.skip_until_branch_end {
                let current_depth = self.flow_contexts.len();
                // Only skip if we're at the same flow depth
                if current_depth == *skip_depth {
                    // If we're skipping, only process the matching CondBranchEnd; skip others
                    if let Instruction::CondBranchEnd { branch_name, .. } = instruction {
                        if branch_name == skip_branch {
                            // Execute this to clear the skip flag using normal machinery
                            match self.execute_instruction(instruction, 0) {
                                Ok(()) => {
                                    if let Some(dest) = self.get_instruction_dest(instruction)
                                        && let Ok(val) = self.get_register(dest)
                                    {
                                        last_result = val.clone();
                                    }
                                }
                                Err(e) => {
                                    self.instruction_pointer = saved_instruction_pointer;
                                    return Err(e);
                                }
                            }
                        }
                        // Advance to next instruction
                        func_ip += 1;
                        continue;
                    } else {
                        // Skip non-CondBranchEnd instructions while waiting for the end of the branch
                        func_ip += 1;
                        continue;
                    }
                }
                // If at different depth, don't skip - let nested flows execute normally
            }

            // Skip remaining cond/match branches (conditions + bodies) until EndFlow
            if let Some(nested_depth) = self.skip_remaining_cond_flow {
                match instruction {
                    Instruction::BeginFlow { .. } => {
                        self.skip_remaining_cond_flow = Some(nested_depth + 1);
                        func_ip += 1;
                        continue;
                    }
                    Instruction::EndFlow { .. } => {
                        if nested_depth > 0 {
                            self.skip_remaining_cond_flow = Some(nested_depth - 1);
                            func_ip += 1;
                            continue;
                        } else {
                            // Target EndFlow - stop skipping, fall through to execute
                            self.skip_remaining_cond_flow = None;
                        }
                    }
                    _ => {
                        func_ip += 1;
                        continue;
                    }
                }
            }

            // Guard: if an EndFlow appears with no matching BeginFlow in this function context,
            // propagate the last_result to the dest register so that subsequent Return instructions
            // can pick up the correct value.
            if let Instruction::EndFlow { dest } = instruction
                && self.flow_contexts.len() <= base_flow_depth
            {
                // No flow context opened within this function – propagate last_result to dest
                // This handles the case where a previous EndFlow set the correct result,
                // but this orphan EndFlow's dest register needs to be updated for Return to work.
                self.set_register(*dest, last_result.clone())?;
                // last_result remains unchanged
                func_ip += 1;
                continue;
            }

            // HOF pipeline fusion: when execution reaches the first stage of a
            // recognized pure pipeline, run the whole chain in one fused pass and
            // skip the original stage instructions. The fused run is pure and
            // writes nothing until it succeeds, so a guard failure (`Deopt`)
            // safely falls through to normal instruction-by-instruction execution.
            if !fused_plans.is_empty()
                && let Some(plan) = fused_plans.iter().find(|p| p.first_stage_ip == func_ip)
            {
                let fused_result = if let Some(range) = plan.range_source {
                    let mut args = Vec::with_capacity(range.args_count as usize);
                    for i in 0..range.args_count {
                        args.push(self.get_register(range.args_start + u32::from(i))?.clone());
                    }
                    crate::lang::runtime::jit_hof::run_pipeline_range(plan, &args)
                } else {
                    let source = self.get_register(plan.source_reg)?.clone();
                    crate::lang::runtime::jit_hof::run_pipeline(plan, &source)
                };
                match fused_result {
                    crate::lang::runtime::jit_hof::FusedRun::Produced(result) => {
                        crate::lang::runtime::jit_hof::record_fused_run();
                        self.set_register(plan.result_reg, result.clone())?;
                        last_result = result;
                        func_ip = plan.last_stage_ip + 1;
                        continue;
                    }
                    crate::lang::runtime::jit_hof::FusedRun::Deopt => {
                        // Fall through to execute the original instructions.
                        crate::lang::runtime::jit_hof::record_fused_deopt();
                    }
                }
            }

            // Handle jump instructions specially - they control the instruction pointer
            match instruction {
                Instruction::Jump { offset } => {
                    func_ip = *offset as usize;
                    continue; // Skip the normal instruction pointer increment
                }
                Instruction::JumpIf { condition, offset } => {
                    let cond_val = self.get_register(*condition)?;
                    if cond_val.is_truthy() {
                        func_ip = *offset as usize;
                        continue;
                    } else {
                        func_ip += 1;
                        continue;
                    }
                }
                Instruction::JumpIfNot { condition, offset } => {
                    let cond_val = self.get_register(*condition)?;
                    if !cond_val.is_truthy() {
                        func_ip = *offset as usize;
                        continue;
                    } else {
                        func_ip += 1;
                        continue;
                    }
                }
                // The commonest instruction: an argument on its way to its
                // slot. Moved, when the plan marks the source dead.
                Instruction::Move { dest, src } => {
                    let dead = moves & flag::FIRST != 0;
                    let value = self.consume_register(*src, dead)?;
                    last_result = value.clone();
                    self.set_register(*dest, value)?;
                    func_ip += 1;
                    continue;
                }
                Instruction::Eq { dest, left, right } => {
                    let left_val = self.get_register(*left)?;
                    let right_val = self.get_register(*right)?;
                    let result = Val::Bool(left_val == right_val);
                    self.set_register(*dest, result.clone())?;
                    last_result = result;
                    func_ip += 1;
                    continue;
                }
                Instruction::StrEndsWith {
                    dest,
                    string,
                    suffix,
                } => {
                    let string_val = self.get_register(*string)?;
                    let suffix_val = self.get_register(*suffix)?;
                    let result = match (&string_val, &suffix_val) {
                        (Val::Str(s), Val::Str(suffix_s)) => Val::Bool(s.ends_with(&**suffix_s)),
                        _ => Val::Bool(false),
                    };
                    self.set_register(*dest, result.clone())?;
                    last_result = result;
                    func_ip += 1;
                    continue;
                }
                Instruction::StrStartsWith {
                    dest,
                    string,
                    prefix,
                } => {
                    let string_val = self.get_register(*string)?;
                    let prefix_val = self.get_register(*prefix)?;
                    let result = match (&string_val, &prefix_val) {
                        (Val::Str(s), Val::Str(prefix_s)) => Val::Bool(s.starts_with(&**prefix_s)),
                        _ => Val::Bool(false),
                    };
                    self.set_register(*dest, result.clone())?;
                    last_result = result;
                    func_ip += 1;
                    continue;
                }
                _ => {}
            }

            // A call replaces `last_result` with its own when it returns.
            // Until then the previous one may hold the collection the call
            // receives, and a writer copies a collection something else
            // holds. (Only the calls whose result is tracked below.)
            if writes_part(instruction)
                || matches!(
                    instruction,
                    Instruction::Call { .. }
                        | Instruction::CallNative { .. }
                        | Instruction::CallUserFunction { .. }
                        | Instruction::CallLibBuiltin { .. }
                )
            {
                last_result = Val::Null;
            }
            match self.execute_instruction(instruction, moves) {
                Ok(()) => {
                    self.release_operands(instruction, moves);
                    // For functions, we typically want the result of the last instruction
                    // For now, we'll use a simple heuristic to get the result
                    match instruction {
                        Instruction::LoadConst { dest, .. }
                        | Instruction::Move { dest, .. }
                        | Instruction::Add { dest, .. }
                        | Instruction::Call { dest, .. }
                        | Instruction::CallNative { dest, .. }
                        | Instruction::LoadVar { dest, .. }
                        | Instruction::LoadVarOrDefault { dest, .. }
                        | Instruction::LoadScoped { dest, .. }
                        | Instruction::CaptureVar { dest, .. }
                        | Instruction::LoadFunctionRef { dest, .. }
                        | Instruction::EndFlow { dest, .. }
                        | Instruction::Pipe { dest, .. }
                        | Instruction::DefineFunction { dest, .. }
                        | Instruction::DotAccess { dest, .. }
                        | Instruction::DynamicDotAccess { dest, .. }
                        | Instruction::DotAccessOrDefault { dest, .. }
                        | Instruction::GetTypePath { dest, .. }
                        | Instruction::IsType { dest, .. }
                        | Instruction::TemplateInterpolate { dest, .. }
                        | Instruction::CallLibBuiltin { dest, .. }
                        | Instruction::CallUserFunction { dest, .. }
                        | Instruction::ExtractInnerVal { dest, .. }
                        | Instruction::ConstructTyped { dest, .. } => {
                            // Get the result from the destination register
                            if let Ok(val) = self.get_register(*dest) {
                                last_result = val.clone();
                            }
                        }
                        Instruction::DotSet { object, .. }
                        | Instruction::DynamicDotSet { object, .. } => {
                            if let Ok(val) = self.get_register(*object) {
                                last_result = val.clone();
                            }
                        }
                        Instruction::VecAppend { vec, .. } => {
                            if let Ok(val) = self.get_register(*vec) {
                                last_result = val.clone();
                            }
                        }
                        Instruction::SetElement { collection, .. } => {
                            if let Ok(val) = self.get_register(*collection) {
                                last_result = val.clone();
                            }
                        }
                        Instruction::Return { value } => {
                            // Return instruction - capture the return value
                            if let Ok(val) = self.get_register(*value) {
                                last_result = val.clone();
                                tracing::trace!("VM: Captured return value: {:?}", last_result);
                            }
                        }
                        _ => {
                            // Instructions that don't produce values
                        }
                    }
                }
                Err(e) => {
                    // Restore instruction pointer and return error
                    let func_name = self.current_debug_function_name().unwrap_or("unknown");
                    tracing::trace!("[{}] Error during function execution: {:?}", func_name, e);
                    self.instruction_pointer = saved_instruction_pointer;
                    return Err(e);
                }
            }

            // Advance instruction pointer for normal instructions
            func_ip += 1;
        }

        // Restore the instruction pointer
        self.instruction_pointer = saved_instruction_pointer;

        // Function execution complete
        Ok(FunctionExecutionResult::Value(last_result))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lang::bytecode::BytecodeProgram;
    use crate::lang::compiler::Compiler;
    use crate::lang::event::{Event, EventPublisher, ExecutionContext};
    use crate::lang::parser::parse_hot;
    use parking_lot::Mutex;
    use std::future::Future;
    use std::pin::Pin;

    // The dispatch ranking the static checker mirrors: a refinement the
    // argument satisfies, its own type, a conversion or union member, `Any`,
    // then a name nothing declares. A declared type the argument isn't takes
    // nothing.
    #[test]
    fn overload_param_rank_orders_the_ways_a_type_takes_an_argument() {
        use crate::lang::bytecode::{TypeKind, TypeMeta};
        let mut program = BytecodeProgram::new();
        let meta = |kind| TypeMeta {
            kind,
            refined: false,
            open: false,
        };
        program
            .type_meta
            .insert("::a/Draft".into(), meta(TypeKind::Struct { info: None }));
        program
            .type_meta
            .insert("::a/Paid".into(), meta(TypeKind::Struct { info: None }));
        program.type_meta.insert(
            "::a/Meters".into(),
            meta(TypeKind::Newtype { base: "Int".into() }),
        );
        program.type_meta.insert(
            "::a/Num".into(),
            meta(TypeKind::Newtype {
                base: "Int | Dec".into(),
            }),
        );
        for variant in ["Ok", "Err"] {
            program.type_meta.insert(
                format!("::hot::type/Result.{variant}"),
                meta(TypeKind::Variant {
                    enum_name: "::hot::type/Result".into(),
                    payload: Some("Any".into()),
                }),
            );
        }
        let untested = |_: &str| None;
        let types = RankTypes {
            program: &program,
            tested: &untested,
        };
        let rank = |declared: &str, actual: &str| {
            overload_param_rank(declared, actual, ArgShape::default(), &types)
        };

        assert_eq!(rank("::a/Draft", "::a/Draft"), Some(OVERLOAD_RANK_EXACT));
        assert_eq!(rank("::a/Draft", "::a/Paid"), None, "another record");
        assert_eq!(
            rank("::a/Draft", "Map"),
            Some(OVERLOAD_RANK_LOOSE),
            "a plain Map is record data"
        );
        assert_eq!(rank("::a/Meters", "Map"), None);
        assert_eq!(
            rank("::a/Draft | ::a/Paid", "::a/Paid"),
            Some(OVERLOAD_RANK_LOOSE)
        );
        assert_eq!(
            rank("Int", "::a/Meters"),
            Some(OVERLOAD_RANK_CONVERT),
            "a newtype at its base"
        );
        assert_eq!(
            rank("Dec", "Int"),
            Some(OVERLOAD_RANK_CONVERT),
            "an Int at Dec"
        );
        assert_eq!(
            rank("Int", "Dec"),
            Some(OVERLOAD_RANK_CONVERT),
            "a Dec at Int"
        );
        assert_eq!(rank("Int", "Int"), Some(OVERLOAD_RANK_EXACT));
        assert_eq!(
            rank("Int | Str", "Int"),
            Some(OVERLOAD_RANK_LOOSE),
            "a union naming the argument's own type beats a conversion"
        );
        assert_eq!(
            rank("::a/Num", "Int"),
            Some(OVERLOAD_RANK_CONVERT),
            "a plain value at a newtype"
        );
        assert_eq!(rank("::a/Num", "Bool"), None);
        assert_eq!(rank("Any", "::a/Paid"), Some(OVERLOAD_RANK_ANY));
        assert_eq!(
            rank("::hot::type/Result.Ok", "Int"),
            Some(OVERLOAD_RANK_LOOSE),
            "a value is an Ok"
        );
        assert_eq!(
            rank("::hot::type/Result.Ok", "::hot::type/Result.Err"),
            None
        );
        let unknown = rank("::nowhere/Thing", "Int");
        assert!(
            unknown.is_none_or(|rank| rank > OVERLOAD_RANK_ANY),
            "a name nothing declares ranks below Any: {unknown:?}"
        );

        let satisfied = |member: &str| (member == "::a/Pos").then_some(true);
        let tested = RankTypes {
            program: &program,
            tested: &satisfied,
        };
        assert_eq!(
            overload_param_rank("::a/Pos", "Int", ArgShape::default(), &tested),
            Some(OVERLOAD_RANK_REFINED),
            "a satisfied refinement outranks its base"
        );
        let failed = |member: &str| (member == "::a/Pos").then_some(false);
        let tested = RankTypes {
            program: &program,
            tested: &failed,
        };
        assert_eq!(
            overload_param_rank("::a/Pos", "Int", ArgShape::default(), &tested),
            None
        );
    }

    // Regression (nested-Err bug): the escalation halt for an unhandled
    // Result.Err must carry the payload's actual message, never the
    // opaque "Error Result encountered" placeholder.
    #[test]
    fn test_result_err_message_extraction() {
        // Plain string payload (the common native err_val shape)
        assert_eq!(
            VirtualMachine::result_err_message(&Val::from("connection refused")),
            "connection refused"
        );

        // Map payloads: msg, then message, are preferred
        let mut m = ValIndexMap::default();
        m.insert(Val::from("msg"), Val::from("boom"));
        assert_eq!(VirtualMachine::result_err_message(&Val::map(m)), "boom");
        let mut m = ValIndexMap::default();
        m.insert(Val::from("message"), Val::from("pg: relation missing"));
        m.insert(Val::from("code"), Val::from("42P01"));
        assert_eq!(
            VirtualMachine::result_err_message(&Val::map(m)),
            "pg: relation missing"
        );

        // Defensive: a nested Result.Err payload still surfaces the
        // innermost message.
        let nested = Val::err(Val::from("inner reason"));
        assert_eq!(VirtualMachine::result_err_message(&nested), "inner reason");

        // Null payload keeps the legacy placeholder
        assert_eq!(
            VirtualMachine::result_err_message(&Val::Null),
            "Error Result encountered"
        );
    }

    /// A spread stops at the size any collection may have, so `[...v, ...v]`
    /// in a loop can't take all memory.
    #[test]
    fn what_a_spread_adds_is_limited() {
        let max = crate::lang::runtime::limits::max_collection_size();
        assert!(check_spread_size(max - 1, 1).is_ok());
        assert!(check_spread_size(max, 1).is_err());
        assert!(check_spread_size(usize::MAX, 2).is_err());
    }

    // A core function declared in two namespaces must resolve the same way
    // by name (`resolve`, parallel-flow captures) as through the core
    // variable registry (direct calls, `map(xs, f)`): the last declaration.
    #[test]
    fn test_core_function_lookup_takes_last_declaration() {
        let source = r#"
            ::first ns

            shout meta {core: true} fn (s: Str): Str { "first" }

            ::second ns

            shout meta {core: true} fn (s: Str): Str { "second" }
        "#;
        let mut program = parse_hot(source).expect("test source should parse");
        let core_variables =
            crate::lang::compiler::core_registry::extract_core_variables_from_ast(&program);
        let mut compiler = Compiler::new();
        compiler
            .compile_program_unchecked(&mut program)
            .expect("test source should compile");
        let vm = VirtualMachine::new(
            compiler.get_program_arc(),
            None,
            compiler.get_function_mapping_arc(),
            compiler.get_core_functions_arc(),
            compiler.get_type_implementations_arc(),
            Arc::new(core_variables),
            None,
        );

        assert_eq!(
            vm.lookup_core_function_name("shout").as_deref(),
            Some("::second/shout")
        );
        // Each answer is kept, no answer too: a lambda asks again on every
        // call for a name that nothing binds.
        assert_eq!(vm.lookup_core_function_name("whisper"), None);
        for (name, answer) in [("shout", Some("::second/shout")), ("whisper", None)] {
            let kept = vm.core_name_memo.borrow().get(name).cloned();
            assert_eq!(kept, Some(answer.map(str::to_string)), "{name}");
            assert_eq!(vm.lookup_core_function_name(name).as_deref(), answer);
        }
        assert_eq!(vm.find_best_function_overload("::first/hush", &[]), None);
        assert_eq!(
            vm.variadic_memo.borrow().get("::first/hush/0"),
            Some(&None),
            "a call by name of a function that isn't there"
        );
        // A function value, as `LoadFunctionRef` loads it.
        assert_eq!(
            vm.lookup_core_variable("shout"),
            Some(crate::lang::runtime::function_ref::function_ref(
                "::second/shout".to_string()
            ))
        );
    }

    #[tokio::test]
    async fn pre_admitted_vm_rechecks_lifecycle_before_execution() {
        let db = Arc::new(crate::db::test_db().await);
        let data = crate::db::insert_test_data(&db).await.unwrap();
        let (org, env, stream) = (data.org_id, data.env_id, data.stream_id);
        let runs = [uuid::Uuid::now_v7(), uuid::Uuid::now_v7()];
        crate::db::Run::admit_executions(&db, &org, &env, &runs)
            .await
            .unwrap();
        let start = |run_id| {
            let db = Arc::clone(&db);
            tokio::task::spawn_blocking(move || {
                let _guard = enter_pre_admitted_execution(org, env, run_id);
                let mut vm = VirtualMachine::new(
                    Arc::new(BytecodeProgram::new()),
                    None,
                    Arc::default(),
                    Arc::default(),
                    Arc::default(),
                    Arc::new(CoreVariableRegistry::new()),
                    None,
                );
                vm.set_database_pool(db);
                vm.set_execution_context(ExecutionContext::new(
                    run_id,
                    stream,
                    4,
                    Some(env),
                    None,
                    Some(org),
                    None,
                ));
                vm.admit_execution().map_err(admission_failure)
            })
        };
        start(runs[0]).await.unwrap().unwrap();
        let crate::db::DatabasePool::Sqlite(pool) = db.as_ref() else {
            unreachable!()
        };
        sqlx::query("UPDATE org SET lifecycle_state='suspended' WHERE org_id=?")
            .bind(org)
            .execute(pool)
            .await
            .unwrap();
        let error = start(runs[1]).await.unwrap().unwrap_err();
        assert!(error.starts_with(RUN_ADMISSION_DEFERRED), "{error}");

        // A missing or mismatched org/env scope is a permanent refusal
        // (`[run-quota]`), not a deferred admission retry.
        let wrong_org = uuid::Uuid::now_v7();
        let db_wrong = Arc::clone(&db);
        let wrong_run = uuid::Uuid::now_v7();
        let wrong_error = tokio::task::spawn_blocking(move || {
            let _guard = enter_pre_admitted_execution(wrong_org, env, wrong_run);
            let mut vm = VirtualMachine::new(
                Arc::new(BytecodeProgram::new()),
                None,
                Arc::default(),
                Arc::default(),
                Arc::default(),
                Arc::new(CoreVariableRegistry::new()),
                None,
            );
            vm.set_database_pool(db_wrong);
            vm.set_execution_context(ExecutionContext::new(
                wrong_run,
                stream,
                4,
                Some(env),
                None,
                Some(wrong_org),
                None,
            ));
            vm.admit_execution().map_err(admission_failure)
        })
        .await
        .unwrap()
        .unwrap_err();
        assert!(
            !wrong_error.starts_with(RUN_ADMISSION_DEFERRED),
            "scope mismatch should not defer as admission retry: {wrong_error}"
        );
        assert!(wrong_error.contains("[run-quota]"), "{wrong_error}");
    }

    #[test]
    fn test_vm_basic_execution() {
        let program = Arc::new(BytecodeProgram::new());
        let mut vm = VirtualMachine::new(
            program,
            None,
            Arc::new(IndexMap::new()),
            Arc::new(IndexMap::new()),
            Arc::new(IndexMap::new()),
            Arc::new(CoreVariableRegistry::new()),
            None,
        );
        let result = vm.execute();
        assert!(result.is_ok());
    }

    // Regression (nested-Err bug): natives that error by returning an
    // already-wrapped Result.Err (tcp/tls/http/... err_val helpers) must
    // pass through dispatch unchanged — wrapping again produced
    // Err(Err(msg)), which is-err/err-value could not handle.
    #[test]
    fn test_dispatch_hotlib_err_is_idempotent() {
        let program = Arc::new(BytecodeProgram::new());
        let mut vm = VirtualMachine::new(
            program,
            None,
            Arc::new(IndexMap::new()),
            Arc::new(IndexMap::new()),
            Arc::new(IndexMap::new()),
            Arc::new(CoreVariableRegistry::new()),
            None,
        );

        // Pre-wrapped Err passes through unchanged
        let wrapped = Val::err(Val::from("connection refused"));
        let out = vm.dispatch_hotlib_err(wrapped.clone()).unwrap();
        assert_eq!(out, wrapped);
        assert!(out.unwrap_err().is_some_and(|p| !p.is_err()));

        // Bare payload gets wrapped exactly once
        let out = vm.dispatch_hotlib_err(Val::from("parse error")).unwrap();
        assert!(out.is_err());
        assert_eq!(out.unwrap_err(), Some(&Val::from("parse error")));
    }

    #[test]
    fn test_vm_with_hot_ast() {
        let bytecode_program = Arc::new(BytecodeProgram::new());
        let hot_ast = crate::lang::ast::HotAst::from_program(crate::lang::ast::Program {
            namespaces: indexmap::IndexMap::new(),
            current_namespace: crate::lang::ast::NsPath::default(),
        });

        let mut vm = VirtualMachine::new(
            bytecode_program,
            Some(Arc::new(hot_ast)),
            Arc::new(IndexMap::new()),
            Arc::new(IndexMap::new()),
            Arc::new(IndexMap::new()),
            Arc::new(CoreVariableRegistry::new()),
            None,
        );
        let result = vm.execute();

        assert!(
            result.is_ok(),
            "VM execution with AST failed: {:?}",
            result.err()
        );
    }

    /// The scalar fast path in `prepare_call_arg` skips `unwrap_result_if_ok`
    /// and `resolve_variable_references_in_val`. That is only correct if scalar
    /// `Val`s never carry a `Result` wrapper or an unresolved variable
    /// reference (those are represented as tagged `Map`/`Box`, which take the
    /// slow path). Lock the invariant: every scalar must pass through unchanged.
    #[test]
    fn prepare_call_arg_passes_scalars_through_unchanged() {
        let program = Arc::new(BytecodeProgram::new());
        let mut vm = VirtualMachine::new(
            program,
            None,
            Arc::new(IndexMap::new()),
            Arc::new(IndexMap::new()),
            Arc::new(IndexMap::new()),
            Arc::new(CoreVariableRegistry::new()),
            None,
        );

        let scalars = [
            crate::val::Val::Int(42),
            crate::val::Val::Dec(fastnum::D256::from(7)),
            crate::val::Val::from("a string that is not a var ref"),
            crate::val::Val::Bool(true),
            crate::val::Val::Byte(0xAB),
            crate::val::Val::bytes(vec![1, 2, 3]),
            crate::val::Val::Null,
        ];

        for scalar in scalars {
            let prepared = vm
                .prepare_call_arg(scalar.clone())
                .expect("scalar prepare_call_arg should not error");
            assert_eq!(
                prepared, scalar,
                "scalar {scalar:?} must pass through prepare_call_arg unchanged"
            );
        }
    }

    struct RecordingEventPublisher {
        event_types: Mutex<Vec<String>>,
    }

    impl EventPublisher for RecordingEventPublisher {
        fn publish(&self, _ctx: &ExecutionContext, event: Event) {
            self.event_types.lock().push(event.event_type);
        }

        fn shutdown(&self) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
            Box::pin(async { Ok(()) })
        }
    }

    #[test]
    fn parallel_branches_inherit_event_publisher() {
        let source = r#"
            ::test ns

            run fn () {
                parallel {
                    a call-lib(::hot::event/send, ["parallel:a", {}])
                    b call-lib(::hot::event/send, ["parallel:b", {}])
                }
            }
        "#;
        let mut program = parse_hot(source).expect("test source should parse");
        let mut compiler = Compiler::new();
        compiler
            .compile_program_unchecked(&mut program)
            .expect("test source should compile");

        let bytecode = compiler.get_program_arc();
        let recording_publisher = Arc::new(RecordingEventPublisher {
            event_types: Mutex::new(Vec::new()),
        });
        let publisher: Arc<dyn EventPublisher> = recording_publisher.clone();
        let env_id = uuid::Uuid::now_v7();
        let stream_id = uuid::Uuid::now_v7();
        let mut vm = VirtualMachine::new(
            bytecode,
            None,
            compiler.get_function_mapping_arc(),
            compiler.get_core_functions_arc(),
            compiler.get_type_implementations_arc(),
            Arc::new(CoreVariableRegistry::new()),
            None,
        );
        vm.set_execution_context(ExecutionContext::new(
            uuid::Uuid::now_v7(),
            stream_id,
            4,
            Some(env_id),
            Some(uuid::Uuid::now_v7()),
            Some(uuid::Uuid::now_v7()),
            Some(uuid::Uuid::now_v7()),
        ));
        vm.set_event_publisher(publisher.clone());
        vm.execute().expect("module init should run");

        let result = vm
            .call_function_bypassing_unified_lookup("::test/run", &[])
            .expect("parallel flow should run");

        assert!(
            !result.to_string().contains("no event publisher configured"),
            "parallel branch lost event publisher: {result}"
        );
        let mut event_types = recording_publisher.event_types.lock().clone();
        event_types.sort();
        assert_eq!(
            event_types,
            vec!["parallel:a".to_string(), "parallel:b".to_string()]
        );
    }

    /// Shared harness: compile a two-namespace program where `::my::bool/if`
    /// mirrors hot-std's core lazy `if` (the inline-if transform keys on a
    /// core function whose qualified name ends in "::bool/if"), then run a
    /// function under the given JIT mode and return its result.
    fn run_recursion_source(source: &str, entry: &str, args: &[Val], jit: &str) -> Val {
        compile_test_vm(source, jit)
            .call_function_bypassing_unified_lookup(entry, args)
            .expect("entry function should run")
    }

    /// Compile `source` and run its module init under the given JIT mode.
    fn compile_test_vm(source: &str, jit: &str) -> VirtualMachine {
        let mut program = parse_hot(source).expect("test source should parse");
        let mut compiler = Compiler::new();
        compiler
            .compile_program_unchecked(&mut program)
            .expect("test source should compile");

        let mut vm = VirtualMachine::new(
            compiler.get_program_arc(),
            None,
            compiler.get_function_mapping_arc(),
            compiler.get_core_functions_arc(),
            compiler.get_type_implementations_arc(),
            Arc::new(CoreVariableRegistry::new()),
            Some(crate::val!({"jit": jit})),
        );
        vm.execute().expect("module init should run");
        vm
    }

    /// `compile_test_vm`, through the checked compile that builds `where`
    /// checks.
    pub(super) fn compile_checked_test_vm(source: &str, conf: Val) -> VirtualMachine {
        let mut program = parse_hot(source).expect("test source should parse");
        let mut compiler = Compiler::new();
        compiler
            .compile_program(&mut program)
            .expect("test source should compile");
        let mut vm = VirtualMachine::new(
            compiler.get_program_arc(),
            None,
            compiler.get_function_mapping_arc(),
            compiler.get_core_functions_arc(),
            compiler.get_type_implementations_arc(),
            Arc::new(CoreVariableRegistry::new()),
            Some(conf),
        );
        vm.execute().expect("module init should run");
        vm
    }

    #[test]
    fn a_branch_clears_only_its_own_failure() {
        let vm = compile_checked_test_vm("::test ns\nx 1\n", crate::val!({}));
        let fork = vm
            .fork(Arc::new(vm.host_context_snapshot()))
            .expect("not nested");
        let branch_of = |flow: &VirtualMachine| {
            let mut branch = fork.vm();
            branch.failure_state = VmFailureState::of_branch(&flow.failure_state);
            branch
        };
        let (a, b) = (branch_of(&vm), branch_of(&vm));
        let inner = branch_of(&a);

        // Until a branch ends with its failure, nothing else sees it.
        a.set_failure("contained".to_string(), Val::Null);
        assert!(a.has_failed() && inner.has_failed());
        assert!(!b.has_failed() && !vm.has_failed());
        b.set_failure_plain_vm_error("b halts".to_string(), Val::from(1i64));
        a.reset_failure_state();
        assert!(!a.has_failed() && !inner.has_failed() && b.has_failed());

        // The flow's failure is every branch's, at any depth, and only the
        // flow's VM clears it.
        b.failure_state.publish();
        for vm in [&vm, &a, &inner] {
            assert!(vm.has_failed());
            let failure = vm.get_failure().expect("recorded");
            assert_eq!(failure.msg, "b halts");
            assert!(failure.plain_vm_error && !failure.consumed);
        }
        assert!(a.flow_has_halted() && inner.flow_has_halted() && !vm.flow_has_halted());
        a.reset_failure_state();
        inner.reset_failure_state();
        let halt = inner
            .propagate_jit_halt(false)
            .expect_err("the flow failed");
        assert!(halt.to_string().contains("b halts"), "{halt}");
        assert!(inner.has_failed() && a.has_failed() && vm.has_failed());

        // The first failure stays the flow's.
        a.set_failure("a halts later".to_string(), Val::Null);
        a.failure_state.publish();
        assert_eq!(vm.get_failure().expect("recorded").msg, "b halts");
        vm.reset_failure_state();
        assert!(!vm.has_failed() && vm.get_failure().is_none());
    }

    #[test]
    fn a_branch_vm_takes_the_dispatch_tables_of_its_run() {
        let source = r#"
::test ns

Port type Int where ::hot::cmp/lte(%, 65535)

of fn (port: Port): Str { "port" }, (name: Str): Str { "name" }
"#;
        let mut vm = compile_checked_test_vm(source, crate::val!({}));
        let host_context = Arc::new(vm.host_context_snapshot());
        let fork = vm.fork(host_context).expect("not nested");
        let of = vm
            .program
            .functions
            .iter()
            .position(|f| f.name == "::test/of")
            .expect("function is compiled") as FunctionId;

        // What one branch read, its siblings and the run's own VM take.
        let mut first = fork.vm();
        let set = first.overload_set(of).expect("two overloads");
        let types = first.lookup_typed_param_signature(of).expect("typed");
        assert!(first.is_tested_type("::test/Port"));
        let specs = Arc::clone(&first.constraint_spec_cache);
        for vm in [&mut fork.vm(), &mut vm] {
            assert!(Arc::ptr_eq(&vm.overload_set(of).unwrap(), &set));
            let own = vm.lookup_typed_param_signature(of).unwrap();
            assert!(Arc::ptr_eq(&own, &types));
            assert!(vm.is_tested_type("::test/Port"));
            assert!(Arc::ptr_eq(&vm.constraint_spec_cache, &specs));
        }
    }

    // A call site's proof skips the parameter check of that call only: not
    // another function's, and not a later call's.
    #[test]
    fn proven_arguments_skip_only_their_calls_checks() {
        let source = r#"
::test ns

Port type Int where ::hot::cmp/lte(%, 65535)

open fn (port: Port): Int { port }
also fn (port: Port): Int { port }
"#;
        for jit in ["off", "on"] {
            let mut vm = compile_checked_test_vm(source, crate::val!({"jit": jit}));
            let id = |vm: &VirtualMachine, name: &str| {
                vm.program
                    .functions
                    .iter()
                    .position(|f| f.name == name)
                    .expect("function is compiled") as FunctionId
            };
            let open = id(&vm, "::test/open");
            let also = id(&vm, "::test/also");
            let call = |vm: &mut VirtualMachine, name: &str| {
                vm.call_function_bypassing_unified_lookup(name, &[Val::Int(70000)])
                    .expect("the call runs")
            };

            assert!(call(&mut vm, "::test/open").is_err(), "checked, jit={jit}");
            vm.pending_proven = Some((open, 1));
            assert_eq!(
                call(&mut vm, "::test/open"),
                Val::Int(70000),
                "proven, jit={jit}"
            );
            assert!(
                call(&mut vm, "::test/open").is_err(),
                "used once, jit={jit}"
            );
            vm.pending_proven = Some((also, 1));
            assert!(
                call(&mut vm, "::test/open").is_err(),
                "another function's proof, jit={jit}"
            );
            assert!(vm.pending_proven.is_none() && vm.entry_proven.is_none());
        }
    }

    // Constrained functions compile: a raw parameter's prologue check keeps
    // the parameter raw and returns its failure, and a return check runs.
    #[test]
    fn jit_compiles_constrained_functions() {
        let source = r#"
::test ns

Port type Int where ::hot::cmp/lte(%, 65535)

open fn (port: Port): Int { port }
capped fn (n: Int): Int where ::hot::cmp/lte(%, 10) { n }
"#;
        let mut vm = compile_checked_test_vm(source, crate::val!({"jit": {"threshold": 1}}));
        let mut call = |name: &str, arg: i64| {
            vm.call_function_bypassing_unified_lookup(name, &[Val::Int(arg)])
                .expect("the call runs")
        };
        for _ in 0..3 {
            assert_eq!(call("::test/open", 80), Val::Int(80));
            assert_eq!(call("::test/capped", 3), Val::Int(3));
        }
        assert!(call("::test/open", 70000).is_err(), "a failing parameter");
        assert!(call("::test/capped", 11).is_err(), "a failing return");
        for name in ["::test/open", "::test/capped"] {
            let id = vm
                .program
                .functions
                .iter()
                .position(|f| f.name == name)
                .expect("function is compiled") as FunctionId;
            assert!(vm.jit.has_compiled_function(id), "{name} runs compiled");
        }
    }

    /// A recursive function with a return check compiles on raw values: its
    /// non-tail self-calls read their results as the predicted `Int`, and the
    /// return check keeps the raw result.
    #[test]
    fn jit_compiles_self_calls_through_a_return_check() {
        let source = format!(
            "{CORE_IF_PRELUDE}
::test ns

fib fn (n: Int): Int where ::hot::cmp/lte(0, %) {{
    if(::hot::cmp/lte(n, 1), n, ::hot::math/add(fib(::hot::math/sub(n, 1)), fib(::hot::math/sub(n, 2))))
}}
"
        );
        let mut vm = compile_checked_test_vm(&source, crate::val!({"jit": {"threshold": 1}}));
        for _ in 0..3 {
            let result = vm
                .call_function_bypassing_unified_lookup("::test/fib", &[Val::Int(15)])
                .expect("the call runs");
            assert_eq!(result, Val::Int(610));
        }
        let failed = vm
            .call_function_bypassing_unified_lookup("::test/fib", &[Val::Int(-1)])
            .expect("the call runs");
        assert!(failed.is_err(), "a failing return check");
        let id = vm
            .program
            .functions
            .iter()
            .position(|f| f.name == "::test/fib")
            .expect("fib is defined") as FunctionId;
        assert_eq!(
            vm.jit.compiled_result_kinds(id),
            vec![crate::lang::runtime::jit::JitValueKind::Int],
            "fib runs compiled on raw Ints"
        );
    }

    /// A self-recursive body compiles on the raw kind its other branches
    /// return, a nested flow's included. A guess the compiled body can't keep
    /// falls back to owned values: `mixed` returns an Int or a Dec.
    #[test]
    fn jit_compiles_self_recursion_on_raw_values() {
        use crate::lang::runtime::jit::JitValueKind;
        let source = format!(
            "{CORE_IF_PRELUDE}
::test ns

lazy-if fn (n: Int): Int {{
    if(::hot::cmp/lte(n, 1), n, ::hot::math/add(lazy-if(::hot::math/sub(n, 1)), lazy-if(::hot::math/sub(n, 2))))
}}

cond-flow fn cond (n: Int): Int {{
    ::hot::cmp/lte(n, 1) => {{ n }}
    => {{ ::hot::math/add(cond-flow(::hot::math/sub(n, 1)), cond-flow(::hot::math/sub(n, 2))) }}
}}

checked fn (n: Int): Int where ::hot::cmp/lte(0, %) {{
    cond {{
        ::hot::cmp/lte(n, 1) => {{ n }}
        => {{ ::hot::math/add(checked(::hot::math/sub(n, 1)), checked(::hot::math/sub(n, 2))) }}
    }}
}}

halves fn cond (n: Int): Dec {{
    ::hot::cmp/lte(n, 0) => {{ 0.5 }}
    => {{ ::hot::math/add(halves(::hot::math/sub(n, 1)), 0.5) }}
}}

mixed fn cond (n: Int): Any {{
    ::hot::cmp/lte(n, 0) => {{ 0 }}
    => {{ ::hot::math/add(mixed(::hot::math/sub(n, 1)), 0.5) }}
}}

nested fn cond (n: Int): Int {{
    ::hot::cmp/lte(n, 1) => {{ n }}
    => {{
        cond {{
            ::hot::cmp/lte(n, 3) => {{ ::hot::math/add(nested(::hot::math/sub(n, 1)), 1) }}
            => {{ ::hot::math/add(nested(::hot::math/sub(n, 2)), 2) }}
        }}
    }}
}}
"
        );
        let mut vm = compile_checked_test_vm(&source, crate::val!({"jit": {"threshold": 1}}));
        let cases = [
            ("lazy-if", 15, Val::Int(610), JitValueKind::Int),
            ("cond-flow", 15, Val::Int(610), JitValueKind::Int),
            ("checked", 15, Val::Int(610), JitValueKind::Int),
            (
                "halves",
                4,
                Val::Dec(fastnum::D256::from(5) / fastnum::D256::from(2)),
                JitValueKind::Dec,
            ),
            (
                "mixed",
                4,
                Val::Dec(fastnum::D256::from(2)),
                JitValueKind::OwnedVal,
            ),
            ("nested", 9, Val::Int(9), JitValueKind::Int),
        ];
        for (name, arg, expected, kind) in cases {
            let name = format!("::test/{name}");
            for _ in 0..3 {
                let result = vm
                    .call_function_bypassing_unified_lookup(&name, &[Val::Int(arg)])
                    .expect("the call runs");
                assert_eq!(result, expected, "{name}");
            }
            let id = vm
                .program
                .functions
                .iter()
                .position(|f| f.name == name)
                .expect("the function is defined") as FunctionId;
            assert_eq!(vm.jit.compiled_result_kinds(id), vec![kind], "{name}");
        }
        let failed = vm
            .call_function_bypassing_unified_lookup("::test/checked", &[Val::Int(-1)])
            .expect("the call runs");
        assert!(failed.is_err(), "a failing return check");
    }

    const CORE_IF_PRELUDE: &str = r#"
::my::bool ns

if
meta { core: true }
fn
cond (pred: Any, lazy then: Any): Any {
    pred => { do then }
},
cond (pred: Any, lazy then: Any, lazy else: Any): Any {
    pred => { do then }
    => { do else }
}
"#;

    // Regression: tail recursion through if() must TCO. Before the
    // vm-jit-perf work this either overflowed the native stack (killing the
    // process, JIT off) or churned through JIT guard failures for minutes.
    // Depth 10000 is far beyond HOT_MAX_RECURSION_DEPTH (4096), so this only
    // passes when TailCall is emitted and the TCO loop (or the JIT's native
    // loop) actually runs.
    #[test]
    fn deep_tail_recursion_through_if_returns_correct_result() {
        let source = format!(
            "{CORE_IF_PRELUDE}
::test ns

sum-to fn (i: Int, acc: Int): Int {{
    if(lte(i, 0), acc, sum-to(sub(i, 1), add(acc, i)))
}}
"
        );
        for jit in ["off", "on"] {
            let result = run_recursion_source(
                &source,
                "::test/sum-to",
                &[Val::Int(10000), Val::Int(0)],
                jit,
            );
            assert_eq!(
                result,
                Val::Int(50_005_000),
                "sum-to(10000) wrong with jit={jit}"
            );
        }
    }

    // Regression: a runtime error unwinding out of a function or lambda must
    // leave the caller's state as it found it. A caller that contains the
    // error (`contain`, a JIT trampoline) keeps running: before, it ran in the
    // failed callee's namespace and saw its parameters in the namespace
    // registry, which made later lookups fail or read stale values.
    #[test]
    fn failed_call_restores_caller_state() {
        let source = r#"
::helper ns

boom fn (amount: Any): Any {
    add(div(amount, 0), 1)
}

make-boom fn (): Any {
    (amount: Any) { add(div(amount, 0), 1) }
}
"#;
        for jit in ["off", "on"] {
            let mut vm = compile_test_vm(source, jit);
            let lambda = vm
                .call_function_bypassing_unified_lookup("::helper/make-boom", &[])
                .expect("make-boom should run");

            let namespace = vm.current_namespace.clone();
            let scope_depth = vm.scope_stack.len();
            let flow_depth = vm.flow_contexts.len();
            let check = |vm: &VirtualMachine, path: &str| {
                assert_eq!(
                    vm.current_namespace, namespace,
                    "{path}: namespace, jit={jit}"
                );
                assert_eq!(
                    vm.scope_stack.len(),
                    scope_depth,
                    "{path}: scopes, jit={jit}"
                );
                assert_eq!(
                    vm.flow_contexts.len(),
                    flow_depth,
                    "{path}: flows, jit={jit}"
                );
                assert!(
                    vm.namespace_variables
                        .get("::helper")
                        .is_none_or(|vars| !vars.contains_key("amount")),
                    "{path}: parameter binding leaked, jit={jit}"
                );
            };

            let result = vm.call_function_bypassing_unified_lookup("::helper/boom", &[Val::Int(1)]);
            assert!(result.is_err(), "boom should fail, jit={jit}");
            check(&vm, "function");

            // A lambda borrows its registers from the caller's frame, so an
            // error must hand them back. Sentinels stand in for live values.
            vm.registers = (0..32).map(|i| Val::from(format!("caller-{i}"))).collect();
            let registers = vm.registers.clone();
            let result = vm.call_function_value(&lambda, &[Val::Int(1)]);
            assert!(result.is_err(), "the lambda should fail, jit={jit}");
            check(&vm, "lambda");
            assert_eq!(vm.registers, registers, "lambda: registers, jit={jit}");
        }
    }

    // Regression: non-tail self-recursion through cond must not clobber the
    // outer frame's pending intermediates (register indices are per-function
    // and shared across re-entrant calls). Before the vm-jit-perf work this
    // returned wrong results at full speed - fib(20) came back as a small
    // integer instead of 6765.
    #[test]
    fn non_tail_cond_recursion_returns_correct_result() {
        let source = r#"
::test ns

fib-cond fn (n: Int): Int {
    cond {
        lte(n, 1) => n
        => add(fib-cond(sub(n, 1)), fib-cond(sub(n, 2)))
    }
}
"#;
        for jit in ["off", "on"] {
            let result = run_recursion_source(source, "::test/fib-cond", &[Val::Int(20)], jit);
            assert_eq!(result, Val::Int(6765), "fib-cond(20) wrong with jit={jit}");
        }
    }

    // Same clobbering shape, but through inlined if() rather than cond.
    #[test]
    fn non_tail_if_recursion_returns_correct_result() {
        let source = format!(
            "{CORE_IF_PRELUDE}
::test ns

fib fn (n: Int): Int {{
    if(lte(n, 1), n, add(fib(sub(n, 1)), fib(sub(n, 2))))
}}
"
        );
        for jit in ["off", "on"] {
            let result = run_recursion_source(&source, "::test/fib", &[Val::Int(20)], jit);
            assert_eq!(result, Val::Int(6765), "fib(20) wrong with jit={jit}");
        }
    }

    /// Compile `source` and call `entry` under the given JIT mode with a
    /// publisher attached, returning the result and the event types sent.
    fn run_with_events(source: &str, entry: &str, args: &[Val], jit: &str) -> (Val, Vec<String>) {
        let mut vm = compile_test_vm(source, jit);
        let recording_publisher = Arc::new(RecordingEventPublisher {
            event_types: Mutex::new(Vec::new()),
        });
        vm.set_execution_context(ExecutionContext::new(
            uuid::Uuid::now_v7(),
            uuid::Uuid::now_v7(),
            4,
            Some(uuid::Uuid::now_v7()),
            Some(uuid::Uuid::now_v7()),
            Some(uuid::Uuid::now_v7()),
            Some(uuid::Uuid::now_v7()),
        ));
        vm.set_event_publisher(recording_publisher.clone());
        let result = vm
            .call_function_bypassing_unified_lookup(entry, args)
            .expect("entry function should run");
        let mut event_types = recording_publisher.event_types.lock().clone();
        event_types.sort();
        (result, event_types)
    }

    // A match that no arm takes is null. The interpreter returned whatever
    // an earlier call of the same function had left in the result register,
    // so one caller's data reached another; compiled code returned null.
    #[test]
    fn match_with_no_matching_arm_returns_null() {
        let source = r#"
::test ns

grant fn (role: Str): Any {
    match role {
        "admin" => { "all" }
        "viewer" => { "read" }
    }
}

roles fn (): Vec {
    [grant("admin"), grant("guest"), grant("viewer"), grant("intruder")]
}
"#;
        for jit in ["off", "on"] {
            let result = run_recursion_source(source, "::test/roles", &[], jit);
            assert_eq!(
                result,
                Val::vec(vec![
                    Val::from("all"),
                    Val::Null,
                    Val::from("read"),
                    Val::Null
                ]),
                "jit={jit}"
            );
        }
    }

    // The interpreter took a parallel flow's dependency levels only in its
    // main loop, so a parallel flow in a lambda (a parallel branch is one)
    // ran none of its bindings and returned {}. A flow nested in one (a
    // side-effect `cond`, a lambda's own `parallel`) also ended the outer
    // flow's context, dropping its bindings.
    #[test]
    fn parallel_flows_run_their_bindings_wherever_they_are() {
        let source = r#"
::test ns

work fn (tag: Str, v: Int): Int {
    call-lib(::hot::event/send, [tag, {}])
    v
}

in-lambda fn (i: Int): Map {
    f (x) {
        parallel {
            a work("lambda:a", add(x, 1))
            b work("lambda:b", add(x, 2))
        }
    }
    f(i)
}

dependent fn (i: Int): Map {
    a 100
    f (x) {
        parallel {
            a add(x, 1)
            b add(a, 1)
        }
    }
    f(i)
}

nested fn (i: Int): Map {
    parallel {
        a parallel { x add(i, 1)  y add(i, 2) }
        b add(i, 3)
    }
}

with-cond fn (i: Int): Map {
    parallel {
        a add(i, 1)
        cond { lte(0, i) => { "side" } }
        b add(i, 2)
    }
}

helper fn (i: Int): Map {
    parallel { x add(i, 10) }
}

with-call fn (i: Int): Map {
    parallel {
        a add(i, 1)
        helper(i)
        b add(i, 2)
    }
}
"#;
        let map = |entries: &[(&str, Val)]| {
            Val::map_from_iter(entries.iter().map(|(k, v)| (Val::from(*k), v.clone())))
        };
        for jit in ["off", "on"] {
            let (result, events) = run_with_events(source, "::test/in-lambda", &[Val::Int(5)], jit);
            assert_eq!(
                result,
                map(&[("a", Val::Int(6)), ("b", Val::Int(7))]),
                "jit={jit}"
            );
            assert_eq!(events, vec!["lambda:a", "lambda:b"], "jit={jit}");
        }
        // Compiled code runs the bindings in source order, so it can't read
        // a later one; only the interpreter is checked on the rest.
        let run = |entry: &str| run_recursion_source(source, entry, &[Val::Int(5)], "off");
        assert_eq!(
            run("::test/dependent"),
            map(&[("a", Val::Int(6)), ("b", Val::Int(7))])
        );
        assert_eq!(
            run("::test/nested"),
            map(&[
                ("a", map(&[("x", Val::Int(6)), ("y", Val::Int(7))])),
                ("b", Val::Int(8)),
            ])
        );
        assert_eq!(
            run("::test/with-cond"),
            map(&[("a", Val::Int(6)), ("b", Val::Int(7))])
        );
        assert_eq!(
            run("::test/with-call"),
            map(&[("a", Val::Int(6)), ("b", Val::Int(7))])
        );
    }

    // A parallel flow collects its bindings in source order, whichever
    // dependency level each one ran at, as compiled code does.
    #[test]
    fn parallel_flow_collects_in_source_order() {
        let source = r#"
::test ns

k 3

keyed fn parallel (x: Int): All<Map> {
    a add(x, k)
    b x
}

listed fn parallel (i: Int): All<Vec> {
    late add(early, 1)
    early add(i, i)
    other sub(i, 3)
}

last fn parallel (i: Int): Int {
    later add(first, 1)
    first add(i, 1)
}
"#;
        for _ in 0..10 {
            let keyed = run_recursion_source(source, "::test/keyed", &[Val::Int(1)], "off");
            let Val::Map(keyed) = keyed else {
                panic!("expected a Map, got {keyed}");
            };
            let keys: Vec<&Val> = keyed.keys().collect();
            assert_eq!(keys, vec![&Val::from("a"), &Val::from("b")]);
        }
        assert_eq!(
            run_recursion_source(source, "::test/listed", &[Val::Int(1)], "off"),
            Val::vec(vec![Val::Int(3), Val::Int(2), Val::Int(-2)])
        );
        assert_eq!(
            run_recursion_source(source, "::test/last", &[Val::Int(1)], "off"),
            Val::Int(2)
        );
    }

    // `call-lib`'s arguments were compiled twice, once by the generic
    // argument pass and again by `call-lib`'s own, so each side effect in
    // them ran twice (hot-std's `println(message)` converted it twice).
    #[test]
    fn call_lib_evaluates_each_argument_once() {
        let source = r#"
::test ns

bump fn (): Str {
    call-lib(::hot::event/send, ["bumped", {}])
    "sent"
}

run fn (): Any {
    call-lib(::hot::event/send, [bump(), {}])
}
"#;
        for jit in ["off", "on"] {
            let (_, events) = run_with_events(source, "::test/run", &[], jit);
            assert_eq!(events, vec!["bumped", "sent"], "jit={jit}");
        }
    }

    // The overload lookup's trace scan, and the core-name lookup, match a
    // whole name segment: `abs` is not `fabs`.
    #[test]
    fn core_function_lookup_matches_a_whole_name() {
        let source = r#"
            ::first ns

            fabs meta {core: true} fn (n: Int): Int { n }
        "#;
        let mut program = parse_hot(source).expect("test source should parse");
        let core_variables =
            crate::lang::compiler::core_registry::extract_core_variables_from_ast(&program);
        let mut compiler = Compiler::new();
        compiler
            .compile_program_unchecked(&mut program)
            .expect("test source should compile");
        let vm = VirtualMachine::new(
            compiler.get_program_arc(),
            None,
            compiler.get_function_mapping_arc(),
            compiler.get_core_functions_arc(),
            compiler.get_type_implementations_arc(),
            Arc::new(core_variables),
            None,
        );
        assert_eq!(
            vm.lookup_core_function_name("fabs").as_deref(),
            Some("::first/fabs")
        );
        assert_eq!(vm.lookup_core_function_name("abs"), None);
    }
}
