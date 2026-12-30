use crate::lang::bytecode::{
    BytecodeProgram, Constant, FlowResultModifier, FlowType, FunctionId, FunctionInfo, Instruction,
    LambdaInfo,
};
use crate::lang::runtime::jit_hof::{self, FusedRun, PipelinePlan};
use crate::lang::runtime::limits;
use crate::lang::runtime::vm::{
    VirtualMachine, VmError, max_recursion_depth, recursion_limit_message,
};
use crate::val::Val;
use crate::val::ValIndexMap;
use ahash::{AHashMap, AHashSet};
use cranelift_codegen::cursor::{Cursor, FuncCursor};
use cranelift_codegen::ir::{
    AbiParam, FuncRef, InstBuilder, MemFlagsData, StackSlot, StackSlotData, StackSlotKind, Type,
    UserFuncName, types,
};
use cranelift_codegen::settings::{self, Configurable};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext, Variable};
use cranelift_jit::{JITBuilder, JITModule};
use cranelift_module::{Linkage, Module};
use fastnum::D256;
use std::cell::{Cell, RefCell};
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::mem;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

#[cfg(test)]
mod native_parity_tests;
mod numeric_err;
use numeric_err::{Consumer, ErrUseScope, NumericErrUse, numeric_err_use};
#[cfg(test)]
mod runtime_tests;

static GLOBAL_JIT_COMPILE_COUNT: AtomicUsize = AtomicUsize::new(0);
/// Compiled functions and lambdas a VM took from another VM running the same
/// program, instead of compiling them again.
static GLOBAL_JIT_SHARED_COUNT: AtomicUsize = AtomicUsize::new(0);
static GLOBAL_JIT_BAILOUT_COUNT: AtomicUsize = AtomicUsize::new(0);
static GLOBAL_LAMBDA_INTERPRETER_CALL_COUNT: AtomicUsize = AtomicUsize::new(0);
static GLOBAL_LAMBDA_JIT_CALL_COUNT: AtomicUsize = AtomicUsize::new(0);
static GLOBAL_LAMBDA_JIT_FALLBACK_COUNT: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    static JIT_VM_PTR: Cell<*mut VirtualMachine> = const { Cell::new(std::ptr::null_mut()) };
    static JIT_STACK_LIMIT: Cell<u64> = const { Cell::new(0) };
    /// The Dec constants of the code being compiled on this thread, which
    /// the code reads in place (see `owned_dec_constant`).
    static COMPILE_DEC_CONSTANTS: std::cell::RefCell<Vec<std::pin::Pin<Box<D256>>>> =
        const { std::cell::RefCell::new(Vec::new()) };
    /// The flow traces of the code being compiled on this thread (see
    /// `owned_flow_trace`).
    static COMPILE_FLOW_TRACES: std::cell::RefCell<Vec<std::pin::Pin<Box<FlowTrace>>>> =
        const { std::cell::RefCell::new(Vec::new()) };
    /// The fused pipelines of the code being compiled on this thread (see
    /// `owned_fused_plan`).
    static COMPILE_FUSED_PLANS: std::cell::RefCell<Vec<std::pin::Pin<Box<PipelinePlan>>>> =
        const { std::cell::RefCell::new(Vec::new()) };
    /// The values the code being compiled on this thread has baked into it
    /// (see `baked_owned_val`).
    static COMPILE_BAKED_VALS: std::cell::RefCell<Vec<Arc<Val>>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

thread_local! {
    /// The names the compile in progress found unbound in its function's
    /// namespace, as `(namespace, name)`: a call of one went straight to
    /// the core function (see `ShareFacts`).
    static COMPILE_UNBOUND_NAMES: std::cell::RefCell<Vec<(String, String)>> =
        const { std::cell::RefCell::new(Vec::new()) };
    /// Whether the compile in progress made code that depends on how the VM
    /// traces calls (see `ShareFacts`).
    static COMPILE_READ_TRACING: Cell<bool> = const { Cell::new(false) };
}

/// An owned-value handle to `val` for the code being compiled to hold as a
/// constant: a name, a literal, an empty collection to start from.
///
/// The compiled function owns the value, and frees it with its code. The
/// code never drops such a handle (it is `compile_time_owned`), so a handle
/// made with `new_owned_val` had no owner at all: every compile leaked its
/// constants, a failed one included, and each VM compiles afresh.
fn baked_owned_val(val: Val) -> i64 {
    let val = Arc::new(val);
    let raw = Arc::as_ptr(&val) as i64;
    if owned_trace_enabled() {
        eprintln!("BAKE {raw:#x}");
    }
    COMPILE_BAKED_VALS.with(|vals| vals.borrow_mut().push(val));
    raw
}

/// Where the code being compiled reads the Dec constant `value`: memory the
/// compiled function owns. The program it is compiled from can be a
/// temporary (a lambda's synthetic program is dropped once it compiles), so
/// a pointer into its constants would dangle.
/// Where the code being compiled reads `trace`: memory the compiled function
/// owns, as for its Dec constants (see `owned_dec_constant`).
fn owned_flow_trace(trace: FlowTrace) -> *const FlowTrace {
    let trace = Box::pin(trace);
    let ptr: *const FlowTrace = &*trace;
    COMPILE_FLOW_TRACES.with(|traces| traces.borrow_mut().push(trace));
    ptr
}

/// Where the code being compiled reads `plan`: memory the compiled function
/// owns, as for its Dec constants (see `owned_dec_constant`).
fn owned_fused_plan(plan: PipelinePlan) -> *const PipelinePlan {
    let plan = Box::pin(plan);
    let ptr: *const PipelinePlan = &*plan;
    COMPILE_FUSED_PLANS.with(|plans| plans.borrow_mut().push(plan));
    ptr
}

fn owned_dec_constant(value: D256) -> *const D256 {
    // Pinned: the code holds its address.
    let constant = Box::pin(value);
    let ptr: *const D256 = &*constant;
    COMPILE_DEC_CONSTANTS.with(|constants| constants.borrow_mut().push(constant));
    ptr
}

/// Stack compiled code leaves free below its deepest frame, for the helpers
/// and native code it calls: 7 MiB of a [`VM_THREAD_STACK_SIZE`] thread, at
/// most an eighth of a smaller thread's stack (see
/// [`limits::stack_guard_limit`]). Less than the interpreter's reserve, so
/// compiled recursion goes a little deeper than interpreted recursion, and a
/// compiled frame's call back into the interpreter is refused there first.
const JIT_STACK_RESERVE: u64 = 7 * 1024 * 1024;
const JIT_STACK_RESERVE_DIVISOR: u64 = 8;

/// Where the platform doesn't report a thread's stack bounds, the JIT's limit
/// is this far below the stack pointer of the thread's first compiled call.
const JIT_STACK_GUARD_BUDGET: u64 = 60_000_000;

/// A compiled frame's return when its stack guard refused it, which every
/// compiled frame above it returns in turn.
const JIT_STACK_EXHAUSTED: i64 = 1;

/// A compiled frame's return when it would pass [`max_recursion_depth`],
/// which every compiled frame above it returns in turn. (Not 2: helpers
/// return `HALT_SENTINEL`.)
const JIT_RECURSION_LIMIT: i64 = 3;

/// Minimum stack size (bytes) any thread that executes the VM (and therefore may
/// run JIT-compiled code) must be given.
///
/// The interpreter's and the JIT's stack guards leave a few MiB free at the
/// end of a thread's stack (see [`limits::stack_guard_limit`]); the rest is
/// what deep recursion can use before a call is refused with a structured
/// error. The CLI's tokio blocking pool uses 64 MiB stacks; every
/// manually-spawned VM worker thread must match so recursion goes as deep
/// there. Kept strictly greater than `JIT_STACK_GUARD_BUDGET`, which applies
/// where the platform doesn't report a thread's stack bounds.
pub const VM_THREAD_STACK_SIZE: usize = 64 * 1024 * 1024;

const _: () = assert!(VM_THREAD_STACK_SIZE as u64 > JIT_STACK_GUARD_BUDGET);

fn jit_stack_limit() -> u64 {
    JIT_STACK_LIMIT.with(|cell| {
        let mut limit = cell.get();
        if limit == 0 {
            limit = limits::stack_guard_limit(
                JIT_STACK_RESERVE,
                JIT_STACK_RESERVE_DIVISOR,
                JIT_STACK_GUARD_BUDGET,
            );
            cell.set(limit);
        }
        limit
    })
}

/// Whether the current thread is already too deep in its stack to start
/// compiled code.
fn jit_stack_exhausted() -> bool {
    let anchor: u64 = 0;
    let sp = std::ptr::addr_of!(anchor) as u64;
    sp <= jit_stack_limit()
}

/// Whether the current thread has the stack to start compiled code.
pub fn can_start_compiled_code() -> bool {
    !jit_stack_exhausted()
}

/// The depth of the compiled call about to start: the interpreter counts a
/// call as it enters it, so the VM's depth already includes this one.
fn jit_entry_call_depth() -> i64 {
    let vm_ptr = get_jit_vm_ptr();
    if vm_ptr.is_null() {
        return 1;
    }
    let depth = unsafe { &*vm_ptr }.user_function_depth().max(1);
    i64::try_from(depth).unwrap_or(i64::MAX)
}

/// Set the thread-local VM pointer before calling JIT code. Returns the previous
/// value so the caller can restore it (supports re-entrant JIT calls).
pub fn set_jit_vm_ptr(vm: *mut VirtualMachine) -> *mut VirtualMachine {
    JIT_VM_PTR.with(|cell| cell.replace(vm))
}

/// RAII guard that sets the thread-local VM pointer for the duration of a JIT
/// call and restores the previous pointer even when a resumed helper panic
/// unwinds out of the call.
pub struct JitVmPtrGuard {
    prev: *mut VirtualMachine,
}

impl Drop for JitVmPtrGuard {
    fn drop(&mut self) {
        set_jit_vm_ptr(self.prev);
    }
}

/// Install `vm` as the active thread-local JIT VM pointer and return a guard
/// that restores the previous value on drop (including unwind).
pub fn enter_jit_vm_ptr(vm: *mut VirtualMachine) -> JitVmPtrGuard {
    let prev = set_jit_vm_ptr(vm);
    JitVmPtrGuard { prev }
}

/// Retrieve the thread-local VM pointer (used by JIT helper functions).
fn get_jit_vm_ptr() -> *mut VirtualMachine {
    JIT_VM_PTR.with(|cell| cell.get())
}

/// Runtime mode for JIT behavior.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JitMode {
    Disabled,
    Enabled,
}

/// User-visible JIT configuration derived from conf values.
///
/// All settings flow through the standard conf system:
///   - `hot.hot` template (with `::env/get` for env var support)
///   - CLI flags (`--jit.mode`, `--jit.threshold`)
///   - `apply_env_vars` auto-mapping (`HOT_JIT_MODE`, `HOT_JIT_THRESHOLD`)
///
/// The JIT code itself never reads environment variables directly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JitConfig {
    pub mode: JitMode,
    pub threshold: u32,
    /// Kill switch for higher-order-function pipeline fusion. Defaults on; can
    /// be disabled via conf `jit.hof.fusion`, CLI `--jit.hof.fusion`, or env
    /// `HOT_JIT_HOF_FUSION`. Disabling falls back to the per-element lambda-JIT
    /// / interpreter path with no behavior change.
    pub hof_fusion: bool,
    /// Whether the VMs that run one program share their compiled code (see
    /// `SharedJitCode`). Defaults on; conf `jit.share` turns it off, and
    /// each VM then compiles for itself.
    pub share: bool,
}

impl Default for JitConfig {
    fn default() -> Self {
        Self {
            mode: JitMode::Enabled,
            threshold: 100,
            hof_fusion: true,
            share: true,
        }
    }
}

/// The size a function's calls before compiling go up by: one
/// `jit.threshold` for each time a function has this many instructions, and
/// one for a smaller function.
const INSTRUCTIONS_PER_THRESHOLD: usize = 128;

impl JitConfig {
    /// How many calls a function of this many instructions takes to compile.
    ///
    /// What compiling costs grows with the function; what a call gains doesn't:
    /// a call of a `match` with a hundred arms runs one of them. Compiled at a
    /// fixed count, such a function cost ten milliseconds that the program's
    /// remaining calls never earned back. A threshold of 1 asks for compiled
    /// code from the first call, whatever the size.
    fn calls_before_compiling(&self, instructions: usize) -> u32 {
        if self.threshold == 1 {
            return 1;
        }
        let times = (instructions / INSTRUCTIONS_PER_THRESHOLD).max(1);
        self.threshold.saturating_mul(times as u32)
    }

    pub fn from_conf(conf: &Val) -> Self {
        let mut cfg = Self::default();

        // Read mode from conf key "jit.mode".
        // Falls back to checking plain "jit" key (supports HOT_JIT env var
        // auto-mapping which sets conf["jit"] = "value" directly).
        let mode_raw = {
            let from_mode_key = conf.get_str_or_default("jit.mode", "");
            if from_mode_key.is_empty() {
                match conf.get("jit") {
                    Some(Val::Str(s)) => s.to_string(),
                    _ => String::new(),
                }
            } else {
                from_mode_key
            }
        };

        cfg.mode = match mode_raw.trim().to_ascii_lowercase().as_str() {
            "0" | "false" | "off" | "disabled" => JitMode::Disabled,
            _ => JitMode::Enabled,
        };

        cfg.threshold = conf.get_int_or_default("jit.threshold", 100).max(1) as u32;
        cfg.hof_fusion = conf.get_bool_or_default("jit.hof.fusion", true);
        cfg.share = conf.get_bool_or_default("jit.share", true);

        // Gate on platform availability — disable on unsupported targets
        // regardless of what conf says.
        let status = CodeMemoryStatus::detect();
        if status.availability == JitAvailability::Unsupported {
            cfg.mode = JitMode::Disabled;
        }

        cfg
    }

    pub fn is_enabled(&self) -> bool {
        matches!(self.mode, JitMode::Enabled)
    }

    /// HOF pipeline fusion requires JIT enabled and the fusion kill switch on.
    pub fn hof_fusion_enabled(&self) -> bool {
        self.is_enabled() && self.hof_fusion
    }
}

/// High-level code-memory backend selection/reporting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodeMemoryBackend {
    None,
    System,
    Arena,
    AppleMapJit,
}

/// Coarse-grained readiness for native code memory on this platform.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JitAvailability {
    Unsupported,
    Experimental,
    Available,
}

/// Platform/code-memory capability report for diagnostics and gating.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodeMemoryStatus {
    pub availability: JitAvailability,
    pub backend: CodeMemoryBackend,
    pub reason: Option<String>,
}

impl CodeMemoryStatus {
    pub fn detect() -> Self {
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        {
            return Self {
                availability: JitAvailability::Available,
                backend: CodeMemoryBackend::AppleMapJit,
                reason: None,
            };
        }

        #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
        if !membarrier_available() {
            return Self::unavailable(
                "membarrier is unavailable (denied by seccomp?), so compiled code \
                 can't be finalized"
                    .to_string(),
            );
        }

        #[cfg(any(
            all(target_os = "linux", target_arch = "x86_64"),
            all(target_os = "linux", target_arch = "aarch64"),
            all(target_os = "macos", target_arch = "x86_64"),
            all(target_os = "windows", target_arch = "x86_64")
        ))]
        {
            return Self {
                availability: JitAvailability::Available,
                backend: CodeMemoryBackend::System,
                reason: None,
            };
        }

        #[allow(unreachable_code)]
        Self::unavailable(
            "No JIT code-memory backend has been validated for this target".to_string(),
        )
    }

    /// No compiled code, for `reason`.
    pub fn unavailable(reason: String) -> Self {
        Self {
            availability: JitAvailability::Unsupported,
            backend: CodeMemoryBackend::None,
            reason: Some(reason),
        }
    }
}

/// Whether the kernel lets this process use the membarrier syscall, which
/// cranelift-jit needs to finalize code on Linux AArch64 (it panics without
/// it). A seccomp profile can deny it.
#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
fn membarrier_available() -> bool {
    static AVAILABLE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        const MEMBARRIER_CMD_QUERY: libc::c_int = 0;
        // The commands cranelift-jit's flush falls back between.
        const MEMBARRIER_CMD_GLOBAL: libc::c_long = 1;
        const MEMBARRIER_CMD_PRIVATE_EXPEDITED_SYNC_CORE: libc::c_long = 32;
        // SAFETY: QUERY only reports which commands the kernel supports.
        let supported = unsafe { libc::syscall(libc::SYS_membarrier, MEMBARRIER_CMD_QUERY, 0) };
        supported > 0
            && supported & (MEMBARRIER_CMD_GLOBAL | MEMBARRIER_CMD_PRIVATE_EXPEDITED_SYNC_CORE) != 0
    })
}

/// Placeholder abstraction for code-memory ownership/finalization.
///
/// This intentionally starts small: the first implementation goal is to make the
/// allocator/backend choice explicit in Hot before native code emission is added.
pub trait CodeMemoryProvider: Send + Sync {
    fn status(&self) -> &CodeMemoryStatus;
}

#[derive(Debug, Clone)]
pub struct DeferredCodeMemoryProvider {
    status: CodeMemoryStatus,
}

impl DeferredCodeMemoryProvider {
    pub fn new(status: CodeMemoryStatus) -> Self {
        Self { status }
    }
}

impl CodeMemoryProvider for DeferredCodeMemoryProvider {
    fn status(&self) -> &CodeMemoryStatus {
        &self.status
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum JitTypeTag {
    Null,
    Bool,
    Int,
    Dec,
    Str,
    Vec,
    Map,
    TypedMap(String),
    Boxed(String),
    Byte,
    Bytes,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TypeSig {
    pub arity: u8,
    pub args: Vec<JitTypeTag>,
}

impl TypeSig {
    pub fn from_args(args: &[Val]) -> Self {
        let args: Vec<JitTypeTag> = args.iter().map(JitTypeTag::from_val).collect();
        Self {
            arity: args.len() as u8,
            args,
        }
    }

    /// Allocation-free equivalent of `*self == Self::from_args(args)`.
    pub fn matches_args(&self, args: &[Val]) -> bool {
        self.args.len() == args.len()
            && self
                .args
                .iter()
                .zip(args)
                .all(|(tag, arg)| tag.matches_val(arg))
    }
}

impl JitTypeTag {
    /// Allocation-free equivalent of `*self == Self::from_val(val)`.
    /// `from_val` allocates a `String` for typed maps and boxed values, which
    /// is too expensive for a guard that runs on every JIT call.
    pub fn matches_val(&self, val: &Val) -> bool {
        match (self, val) {
            (Self::Null, Val::Null)
            | (Self::Bool, Val::Bool(_))
            | (Self::Int, Val::Int(_))
            | (Self::Dec, Val::Dec(_))
            | (Self::Str, Val::Str(_))
            | (Self::Vec, Val::Vec(_))
            | (Self::Byte, Val::Byte(_))
            | (Self::Bytes, Val::Bytes(_)) => true,
            (Self::Map, Val::Map(map)) => crate::val::tagged_type_name(map).is_none(),
            (Self::TypedMap(name), Val::Map(map)) => {
                crate::val::tagged_type_name(map).is_some_and(|actual| actual == name)
            }
            (Self::Boxed(name), Val::Box(b)) => b.type_name() == name.as_str(),
            _ => false,
        }
    }

    pub fn from_val(val: &Val) -> Self {
        match val {
            Val::Null => Self::Null,
            Val::Bool(_) => Self::Bool,
            Val::Int(_) => Self::Int,
            Val::Dec(_) => Self::Dec,
            Val::Str(_) => Self::Str,
            Val::Vec(_) => Self::Vec,
            Val::Map(map) => crate::val::tagged_type_name(map)
                .map(|name| Self::TypedMap(name.to_owned()))
                .unwrap_or(Self::Map),
            Val::Box(v) => Self::Boxed(v.type_name().to_string()),
            Val::Byte(_) => Self::Byte,
            Val::Bytes(_) => Self::Bytes,
        }
    }
}

#[derive(Debug, Clone)]
pub struct JitFunctionProfile {
    pub call_count: u32,
    pub stable_signature: Option<TypeSig>,
    pub observed_signatures: AHashMap<TypeSig, u32>,
    pub guard_failures: u32,
    pub deopts: u32,
    pub cumulative_compile_time_ms: u64,
    pub do_not_jit: bool,
    /// Signatures whose compilation failed for a reason another signature may
    /// not have. Compiling one again would fail again, so each is tried once
    /// rather than on every call.
    pub failed_signatures: AHashSet<TypeSig>,
    /// Calls with `stable_signature` not yet added to its count in
    /// `observed_signatures` (see [`Self::record_call`]).
    stable_hits: u32,
    /// The call it compiles at (see [`JitConfig::calls_before_compiling`]).
    compile_at: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LambdaJitKey {
    structural_hash: u64,
    register_count: u32,
    is_lazy_param: bool,
    args_signature: TypeSig,
    capture_signature: TypeSig,
    capture_function_names: Vec<Option<String>>,
}

/// A hash of what a lambda is, apart from what it captured and was passed.
fn lambda_structural_hash(lambda: &LambdaInfo) -> u64 {
    // Hashing the full instruction list on every lambda call is O(body);
    // the structural fields are immutable, so compute once and cache.
    lambda.structural_hash(|| {
        let mut hasher = DefaultHasher::new();
        lambda.parameters.hash(&mut hasher);
        lambda.instructions.hash(&mut hasher);
        lambda.register_count.hash(&mut hasher);
        lambda.capture_vars.hash(&mut hasher);
        lambda.defining_namespace.hash(&mut hasher);
        lambda.is_lazy_param.hash(&mut hasher);
        hasher.finish()
    })
}

/// How often a lambda has been called, by its structural hash alone. Kept
/// apart from the per-signature profiles, which cost a key of two
/// signatures and several allocations to reach: most lambdas are called a
/// few times and never get near compiling, and those pay only this count.
#[derive(Debug, Clone, Copy, Default)]
struct LambdaCallCount {
    calls: u32,
    /// Past the threshold: calls now go to the per-signature profiles.
    profiled: bool,
    /// Calls in a row, once profiled, that found nothing compiled and
    /// nothing left to try.
    misses: u32,
    /// The lambda doesn't compile: stop looking.
    gave_up: bool,
}

/// Misses in a row after which a lambda is left to the interpreter.
const LAMBDA_GIVE_UP_AFTER_MISSES: u32 = 64;

impl LambdaJitKey {
    fn new(lambda: &LambdaInfo, args: &[Val], captures: &[Val]) -> Self {
        let structural_hash = lambda_structural_hash(lambda);

        Self {
            structural_hash,
            register_count: lambda.register_count,
            is_lazy_param: lambda.is_lazy_param,
            args_signature: TypeSig::from_args(args),
            capture_signature: TypeSig::from_args(captures),
            capture_function_names: captures
                .iter()
                .map(capture_function_ref_name)
                .collect::<Vec<_>>(),
        }
    }
}

fn capture_function_ref_name(capture: &Val) -> Option<String> {
    if let Val::Box(boxed) = capture
        && let Some(function_ref) = boxed
            .as_any()
            .downcast_ref::<crate::lang::runtime::function_ref::FunctionRef>()
    {
        return Some(function_ref.name().to_string());
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JitValueKind {
    Int,
    Bool,
    Dec,
    Null,
    OwnedVal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RawKind {
    Int,
    Bool,
    Dec,
    Null,
    OwnedVal,
    TypeTag,
    StringConst,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KnownCoreCall {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Min,
    Max,
    Eq,
    Ne,
    Gt,
    Gte,
    Lt,
    Lte,
    Not,
    IsZero,
    IsNull,
    IsSome,
    And,
    Or,
    Length,
    Call,
    Apply,
}

#[derive(Debug, Clone)]
struct AbiLayout {
    offsets: Vec<usize>,
    size: usize,
}

#[derive(Debug, Clone, Copy)]
struct JitHelperRefs {
    poll_cancel: FuncRef,
    copy_dec: FuncRef,
    add_numeric: FuncRef,
    sub_numeric: FuncRef,
    mul_numeric: FuncRef,
    div_numeric: FuncRef,
    mod_numeric: FuncRef,
    ne_numeric: FuncRef,
    eq_numeric: FuncRef,
    eq_general: FuncRef,
    eq_value: FuncRef,
    gt_numeric: FuncRef,
    gte_numeric: FuncRef,
    lt_numeric: FuncRef,
    lte_numeric: FuncRef,
    truthy_general: FuncRef,
    clone_owned_val: FuncRef,
    drop_owned_val: FuncRef,
    call_vm: FuncRef,
    /// `call_vm` for a local function, whose lookups go on into the frame of
    /// the call that defined it: see `needs_vm_scope`.
    call_vm_local: FuncRef,
    /// `call_vm` for a self tail call the compiled loop can't take, and for
    /// one of a local function (see `TailExit`).
    tail_call_vm: FuncRef,
    tail_call_vm_local: FuncRef,
    call_halted: FuncRef,
    binop_general: FuncRef,
    cmp_general: FuncRef,
    order_general: FuncRef,
    is_err: FuncRef,
    failure_err: FuncRef,
    consume_err: FuncRef,
    owned_raw_arg: FuncRef,
    self_call_owned_arg: FuncRef,
    call_vm_by_name: FuncRef,
    promote_to_owned: FuncRef,
    make_vec: FuncRef,
    make_map: FuncRef,
    run_fused_pipeline: FuncRef,
    take_owned_int: FuncRef,
    call_lib: FuncRef,
    call_lib_take: FuncRef,
    dot_access: FuncRef,
    dot_access_or_default: FuncRef,
    merge_maps: FuncRef,
    template_interpolate: FuncRef,
    extract_inner_val: FuncRef,
    ensure_result: FuncRef,
    consume_subject: FuncRef,
    set_element: FuncRef,
    construct_typed: FuncRef,
    lookup_var: FuncRef,
    lookup_var_required: FuncRef,
    vec_push: FuncRef,
    get_type_path: FuncRef,
    is_type_check: FuncRef,
    str_ends_with: FuncRef,
    str_starts_with: FuncRef,
    lookup_var_or_default: FuncRef,
    call_with_spread: FuncRef,
    populate_closure: FuncRef,
    dynamic_dot_access: FuncRef,
    dynamic_dot_set: FuncRef,
    dot_set: FuncRef,
    make_vec_with_spread: FuncRef,
    store_global: FuncRef,
    set_namespace: FuncRef,
    check_constraint: FuncRef,
    check_param: FuncRef,
    set_pending_proven: FuncRef,
    call_native: FuncRef,
    define_function: FuncRef,
    load_scoped: FuncRef,
    capture_var: FuncRef,
    length: FuncRef,
    length_value: FuncRef,
    vec_append: FuncRef,
    is_null: FuncRef,
    check_consumable: FuncRef,
    /// Inline flow tracing, emitted only when calls are traced (see
    /// `FlowTrace`).
    flow_begin: FuncRef,
    flow_end: FuncRef,
    flow_branch: FuncRef,
    flow_unwind: FuncRef,
}

impl JitHelperRefs {
    /// The helpers that never look up a name in the calling frame or run
    /// Hot code that could. A call to a top-level function runs in its own
    /// frame.
    fn scope_free(&self) -> [FuncRef; 52] {
        [
            self.poll_cancel,
            self.call_vm,
            self.tail_call_vm,
            self.call_halted,
            self.template_interpolate,
            self.dot_access,
            self.dot_access_or_default,
            self.dynamic_dot_access,
            self.copy_dec,
            self.add_numeric,
            self.sub_numeric,
            self.mul_numeric,
            self.div_numeric,
            self.mod_numeric,
            self.ne_numeric,
            self.eq_numeric,
            self.eq_general,
            self.eq_value,
            self.gt_numeric,
            self.gte_numeric,
            self.lt_numeric,
            self.lte_numeric,
            self.truthy_general,
            self.clone_owned_val,
            self.drop_owned_val,
            self.binop_general,
            self.cmp_general,
            self.order_general,
            self.is_err,
            self.failure_err,
            self.consume_err,
            self.owned_raw_arg,
            self.self_call_owned_arg,
            self.promote_to_owned,
            self.make_vec,
            self.make_map,
            self.run_fused_pipeline,
            self.take_owned_int,
            self.merge_maps,
            self.extract_inner_val,
            self.set_element,
            self.vec_push,
            self.str_ends_with,
            self.str_starts_with,
            self.make_vec_with_spread,
            self.set_pending_proven,
            self.check_param,
            self.length,
            self.length_value,
            self.vec_append,
            self.is_null,
            self.check_consumable,
        ]
    }
}

/// Whether compiled code calls a helper that looks up a name or runs other
/// Hot code, and so needs its call's frame and namespace set up in the VM.
fn needs_vm_scope(
    func: &cranelift_codegen::ir::Function,
    helper_refs: &JitHelperRefs,
    self_func_ref: FuncRef,
) -> bool {
    use cranelift_codegen::ir::InstructionData;
    let scope_free = helper_refs.scope_free();
    func.layout.blocks().any(|block| {
        func.layout
            .block_insts(block)
            .any(|inst| match func.dfg.insts[inst] {
                InstructionData::Call { func_ref, .. } => {
                    func_ref != self_func_ref && !scope_free.contains(&func_ref)
                }
                InstructionData::CallIndirect { .. } => true,
                _ => false,
            })
    })
}

/// A fused run compiled code has tried, while the pipeline's own stages (the
/// path for a de-opt) are being emitted.
struct OpenFusedRun {
    first_ip: usize,
    /// The instruction after the last stage, where both paths meet.
    resume_ip: usize,
    result_reg: u32,
    /// The block a produced result goes to, and that result.
    produced: cranelift_codegen::ir::Block,
    result: cranelift_codegen::ir::Value,
    /// The registers as they were before the stages.
    kinds_before: Vec<Option<RawKind>>,
    compile_time_owned_before: std::collections::HashSet<usize>,
}

#[derive(Debug, Clone)]
struct ActiveFlowState {
    flow_type: FlowType,
    result_modifier: FlowResultModifier,
    end_ip: usize,
    result_reg: Option<u32>,
    merged_result_kind: Option<RawKind>,
    pre_flow_owned: Vec<usize>,
    accumulator_var: Option<Place>,
    /// Registers that own a value made in the flow outside its arms: a match's
    /// subject, and what each arm's test read. Later tests may read one, and a
    /// flow that goes past the arm still holds it, so an arm's end leaves it.
    flow_header_regs: Vec<usize>,
    /// For Pipe flows: the register holding the last Pipe step result.
    last_pipe_reg: Option<u32>,
    /// For Pipe flows: how many steps have been collected, which numbers the
    /// next step's `All<Map>` key.
    pipe_steps: usize,
    /// When the flow's branches do not all produce the same JIT value kind, the
    /// shared result register cannot be tagged with a single narrow kind (an
    /// earlier branch would store e.g. a raw `Int` while a later branch stores
    /// an `OwnedVal` pointer, and the merge would then reinterpret the raw int
    /// as an `Arc<Val>` pointer — a use-after-free / wild-pointer crash). When
    /// this is set, every branch result is promoted to `OwnedVal` so the merged
    /// register has one uniform, memory-safe kind. Computed once at `BeginFlow`.
    force_owned_result: bool,
    /// A `cond` or `match` with no default arm: when no arm is taken its
    /// result is Null, which the result register holds as the raw `0` it was
    /// loaded with. `EndFlow` gives that path a real Null once the result is
    /// an owned value.
    unmatched_is_null: bool,
    /// The open arm ended in a tail call.
    tail_called: bool,
}

/// A compiled function's module, which frees the function's code memory when
/// it is dropped. (A `JITModule` leaks its code on drop, so that pointers into
/// it stay valid; here only the `JitCompiledFunction` that owns the module
/// calls its code, and callers hold that while they do.)
struct CodeModule(mem::ManuallyDrop<JITModule>);

impl CodeModule {
    fn new(module: JITModule) -> Self {
        Self(mem::ManuallyDrop::new(module))
    }
}

impl std::ops::Deref for CodeModule {
    type Target = JITModule;

    fn deref(&self) -> &JITModule {
        &self.0
    }
}

impl std::ops::DerefMut for CodeModule {
    fn deref_mut(&mut self) -> &mut JITModule {
        &mut self.0
    }
}

// SAFETY: once a function is compiled its module is only held, to be freed
// with the function: the code is called through the entry address read when
// it was finalized (`JitCompiledFunction::entry`), which never touches the
// module. So VMs on several threads can hold and run one compiled function.
unsafe impl Send for CodeModule {}
unsafe impl Sync for CodeModule {}

impl Drop for CodeModule {
    fn drop(&mut self) {
        // SAFETY: the module is taken only here, once, and nothing calls its
        // code once its owner is gone.
        unsafe { mem::ManuallyDrop::take(&mut self.0).free_memory() };
        #[cfg(test)]
        CODE_MODULES_FREED.with(|freed| freed.set(freed.get() + 1));
    }
}

#[cfg(test)]
thread_local! {
    /// How many compiled functions' code this thread has freed.
    static CODE_MODULES_FREED: Cell<usize> = const { Cell::new(0) };
}

/// What a compiled function took from the VM that compiled it, beyond the
/// program and the argument types. Another VM running the same program can
/// run the code when these hold for it too.
struct ShareFacts {
    /// See [`CallNames::tracing`]. `None` when the code makes no calls or
    /// flows of its own to trace, and runs alike whether calls are traced.
    tracing: Option<CallTracing>,
    /// See [`CallNames::fusing`].
    fusing: bool,
    /// See [`CallNames::param_arrows`].
    param_arrows: Box<[ParamArrows]>,
    /// Names the function's namespace didn't bind, so that a call of one
    /// went straight to the core function: `(namespace, name)`.
    unbound: Box<[(Box<str>, Box<str>)]>,
}

impl ShareFacts {
    fn suits_tracing(&self, tracing: CallTracing) -> bool {
        self.tracing.is_none_or(|own| own == tracing)
    }

    fn hold_for(&self, names: &CallNames<'_>) -> bool {
        self.suits_tracing(names.tracing)
            && self.fusing == names.fusing
            && *self.param_arrows == *names.param_arrows
            && !self.unbound.iter().any(|(namespace, name)| {
                names
                    .namespace_variables
                    .and_then(|namespaces| namespaces.get(&**namespace))
                    .is_some_and(|variables| variables.contains_key(&**name))
            })
    }
}

pub struct JitCompiledFunction {
    signature: TypeSig,
    result_kind: JitValueKind,
    /// See `needs_vm_scope`.
    needs_vm_scope: bool,
    /// Held for the code's memory, which it frees. Never read: see `entry`.
    _module: CodeModule,
    /// The address of the code.
    entry: usize,
    share: ShareFacts,
    /// The Dec constants the code reads, held for it (see
    /// `owned_dec_constant`).
    _dec_constants: Vec<std::pin::Pin<Box<D256>>>,
    /// The inline flow traces the code reads, held for it (see
    /// `owned_flow_trace`).
    _flow_traces: Vec<std::pin::Pin<Box<FlowTrace>>>,
    /// The fused pipelines the code runs, held for it (see
    /// `owned_fused_plan`).
    _fused_plans: Vec<std::pin::Pin<Box<PipelinePlan>>>,
    /// The values the code holds as constants, held for it (see
    /// `baked_owned_val`).
    _baked_vals: Vec<Arc<Val>>,
    /// The code opens flow contexts in the VM for the inline flows it
    /// traces; a call closes any an early return left open.
    traces_flows: bool,
    /// The code takes the VM's call counter (see [`CallFrame::counter`]).
    counts_calls: bool,
    /// Argument ABI layout, computed once at compile time. Rebuilding it per
    /// call allocated two Vecs on every VM->JIT boundary crossing.
    arg_layout: AbiLayout,
    /// Result buffer word length, computed once at compile time.
    result_word_len: usize,
    /// The parameters the code gives up at their last read, a bit per
    /// position (see [`crate::lang::moves::taken_parameters`]).
    taken_params: u64,
}

impl JitCompiledFunction {
    /// Allocation-free type guard: checks each runtime arg against the
    /// compiled signature tag in place instead of building a fresh `TypeSig`
    /// (Vec + `String`s for typed maps / boxed values) on every call.
    pub fn matches_args(&self, args: &[Val]) -> bool {
        self.signature.arity as usize == args.len()
            && self
                .signature
                .args
                .iter()
                .zip(args.iter())
                .all(|(tag, val)| tag.matches_val(val))
    }

    /// Whether the code needs its call's frame and namespace set up in the VM
    /// (see `needs_vm_scope`).
    pub fn needs_vm_scope(&self) -> bool {
        self.needs_vm_scope
    }

    /// Whether the code gives up its parameter at `position` at the
    /// parameter's last read, so the VM's frame for the call need not hold it.
    fn takes_param(&self, position: usize) -> bool {
        position < 64 && self.taken_params & (1 << position) != 0
    }

    /// What the VM's frame for a call holds of its parameters, which follow
    /// `captures` captured values in `args`. One the code gives up at its
    /// last read stays out: nothing that looks names up reads it (see
    /// `moves::taken_parameters`), and the frame would hold the value the
    /// code means to write in place.
    pub fn frame_args(&self, args: &[Val], captures: usize) -> Vec<Val> {
        args.iter()
            .enumerate()
            .skip(captures)
            .map(|(position, value)| {
                if self.takes_param(position) {
                    Val::Null
                } else {
                    value.clone()
                }
            })
            .collect()
    }

    /// Whether the thread has the stack to start the code (see `try_call`).
    pub fn can_start(&self) -> bool {
        !jit_stack_exhausted()
    }

    /// [`Self::call`] with arguments the caller gives up: each goes to the
    /// code as it is, so a collection the caller held alone is the code's
    /// alone, for a writer it calls to write in place.
    pub fn call_owned(&self, args: Vec<Val>) -> Result<Val, String> {
        self.call_encoded(|signature, layout, words| {
            signature.encode_args_owned(args, layout, words)
        })
    }

    /// Run the code: `None` when the thread is already too deep in its stack
    /// to start it, for the interpreter to run the call instead (its own
    /// guard leaves more room, so it refuses any call the body makes).
    pub fn try_call(&self, args: &[Val]) -> Result<Option<Val>, String> {
        if jit_stack_exhausted() {
            return Ok(None);
        }
        self.call(args).map(Some)
    }

    /// Run the code. Once it has started, running out of stack or of call
    /// depth fails the call, as it does in the interpreter: running the call
    /// again there would repeat what it already did.
    pub fn call(&self, args: &[Val]) -> Result<Val, String> {
        self.call_encoded(|signature, layout, words| signature.encode_args(args, layout, words))
    }

    fn call_encoded(
        &self,
        encode: impl FnOnce(&TypeSig, &AbiLayout, &mut [u64]) -> Result<(), String>,
    ) -> Result<Val, String> {
        let depth = jit_entry_call_depth();
        let vm_ptr = get_jit_vm_ptr();
        let flow_depth = (self.traces_flows && !vm_ptr.is_null())
            .then(|| unsafe { &*vm_ptr }.flow_context_depth());
        // The arguments and the result cross in word buffers: on the stack
        // for the usual few, so entering compiled code allocates nothing.
        const INLINE_WORDS: usize = 16;
        let mut inline_args = [0u64; INLINE_WORDS];
        let mut heap_args = Vec::new();
        let arg_words = self.arg_layout.word_len();
        let raw_args: &mut [u64] = if arg_words <= INLINE_WORDS {
            &mut inline_args[..arg_words]
        } else {
            heap_args.resize(arg_words, 0);
            &mut heap_args
        };
        encode(&self.signature, &self.arg_layout, raw_args)?;
        let mut inline_result = [0u64; INLINE_WORDS];
        let mut heap_result = Vec::new();
        let raw_result: &mut [u64] = if self.result_word_len <= INLINE_WORDS {
            &mut inline_result[..self.result_word_len]
        } else {
            heap_result.resize(self.result_word_len, 0);
            &mut heap_result
        };
        let fn_ptr = self.entry as *const u8;
        let args = raw_args.as_ptr().cast::<u8>();
        let result = raw_result.as_mut_ptr().cast::<u8>();
        let stack_limit = jit_stack_limit() as i64;
        let ret = if self.counts_calls {
            // Held here, so it outlasts the code whatever the VM does.
            let counter = (!vm_ptr.is_null())
                .then(|| unsafe { &*vm_ptr }.call_counter())
                .flatten();
            let unread = AtomicU64::new(0);
            let counter = counter.as_deref().unwrap_or(&unread);
            let counted = counter.load(Ordering::Relaxed);
            let jit_fn: unsafe extern "C" fn(*const u8, *mut u8, i64, i64, *mut u64) -> i64 =
                unsafe { mem::transmute(fn_ptr) };
            let ret = unsafe { jit_fn(args, result, depth, stack_limit, counter.as_ptr()) };
            // The code counted its call of itself that was refused, which
            // never started.
            if matches!(ret, JIT_STACK_EXHAUSTED | JIT_RECURSION_LIMIT) {
                let count = counter.load(Ordering::Relaxed);
                if count > counted {
                    counter.store(count - 1, Ordering::Relaxed);
                }
            }
            ret
        } else {
            let jit_fn: unsafe extern "C" fn(*const u8, *mut u8, i64, i64) -> i64 =
                unsafe { mem::transmute(fn_ptr) };
            unsafe { jit_fn(args, result, depth, stack_limit) }
        };
        let result = match ret {
            0 => self.result_kind.decode_result(raw_result),
            JIT_STACK_EXHAUSTED => Err(limits::stack_budget_exhausted_message()),
            JIT_RECURSION_LIMIT => {
                let max = max_recursion_depth();
                Err(recursion_limit_message(max, max))
            }
            _ => unsafe { Ok(take_owned_val(ret)) },
        };
        // Flow contexts an early return left open close here, as the
        // interpreter closes those of a call that leaves early.
        if let Some(flow_depth) = flow_depth {
            unsafe { &mut *vm_ptr }.close_flows_from(flow_depth);
        }
        // A helper's panic goes on from here, where it can unwind.
        resume_helper_panic();
        result
    }
}

/// The function a lambda compiles as, and the program to compile it against.
///
/// That is `program` itself unless the lambda calls a function it captured:
/// the call then loads the function by a constant the program doesn't have,
/// and only then is the program copied to add it. (Copying it for every
/// lambda made a compile cost as much as the whole program is large.)
fn synthetic_function_info_from_lambda<'p>(
    program: &'p BytecodeProgram,
    lambda: &LambdaInfo,
    captures: &[Val],
    effective_arity: usize,
) -> Result<(FunctionInfo, std::borrow::Cow<'p, BytecodeProgram>), String> {
    let mut program = std::borrow::Cow::Borrowed(program);
    let arity = u8::try_from(effective_arity)
        .map_err(|_| unsupported_jit_bailout("lambda_arity", "lambda arity exceeds u8"))?;
    let mut param_names = Vec::with_capacity(lambda.capture_vars.len() + lambda.parameters.len());
    param_names.extend(lambda.capture_vars.iter().cloned());
    param_names.extend(lambda.parameters.iter().cloned());

    let mut captured_functions = AHashMap::new();
    for (capture_name, capture_value) in lambda.capture_vars.iter().zip(captures.iter()) {
        if let Val::Box(boxed) = capture_value
            && let Some(function_ref) = boxed
                .as_any()
                .downcast_ref::<crate::lang::runtime::function_ref::FunctionRef>(
            )
        {
            captured_functions.insert(capture_name.clone(), function_ref.name().to_string());
        }
    }

    let mut instructions = lambda.instructions.clone();
    if !captured_functions.is_empty() {
        for instruction in &mut instructions {
            if let Instruction::LoadVar { dest, var_name } = instruction
                && let Some(Constant::Val(Val::Str(name))) =
                    program.constants.get(*var_name as usize)
                && let Some(function_name) = captured_functions.get(name.as_ref())
            {
                let function_const = program.constants.len() as u32;
                program
                    .to_mut()
                    .constants
                    .push(Constant::FunctionRef(function_name.clone().into()));
                *instruction = Instruction::LoadConst {
                    dest: *dest,
                    constant: function_const,
                };
            }
        }
    }

    let function_info = FunctionInfo {
        name: "<lambda>".to_string(),
        namespace: lambda.defining_namespace.clone(),
        arity,
        is_variadic: false,
        param_names,
        param_types: Vec::new(),
        return_type: 0,
        lazy_params: vec![false; effective_arity],
        flow_type: None,
        instructions,
        register_count: lambda.register_count,
        // The lambda's own plan: the rewrite above replaces instructions in
        // place, so each entry still belongs to its instruction.
        moves: lambda.moves.clone(),
        source: None,
    };
    Ok((function_info, program))
}

impl Default for JitFunctionProfile {
    fn default() -> Self {
        Self {
            call_count: 0,
            stable_signature: None,
            observed_signatures: AHashMap::new(),
            guard_failures: 0,
            deopts: 0,
            cumulative_compile_time_ms: 0,
            do_not_jit: false,
            failed_signatures: AHashSet::new(),
            stable_hits: 0,
            compile_at: 0,
        }
    }
}

impl JitFunctionProfile {
    pub fn record_call(&mut self, args: &[Val]) {
        self.call_count = self.call_count.saturating_add(1);

        // Nearly every call repeats the stable signature, and one more of it
        // leaves it the most seen. Count those apart, so the usual call
        // builds no signature and touches no map: profiling every call that
        // way cost about a fifth of the interpreter's time.
        if let Some(stable) = &self.stable_signature
            && stable.matches_args(args)
        {
            self.stable_hits = self.stable_hits.saturating_add(1);
            return;
        }
        if self.stable_hits > 0
            && let Some(stable) = &self.stable_signature
            && let Some(count) = self.observed_signatures.get_mut(stable)
        {
            *count = count.saturating_add(self.stable_hits);
        }
        self.stable_hits = 0;

        let sig = TypeSig::from_args(args);
        let count = self.observed_signatures.entry(sig.clone()).or_insert(0);
        *count = count.saturating_add(1);

        self.stable_signature = self
            .observed_signatures
            .iter()
            .max_by_key(|(_, seen)| *seen)
            .map(|(sig, _)| sig.clone());
    }
}

/// The compiled code of one program, for every VM that runs it.
///
/// A VM used to compile for itself alone, so each run of a build, each test
/// and each parallel branch warmed up and compiled the same functions again.
/// Now a VM publishes what it compiles here, and takes what is here in
/// place of compiling (see `ShareFacts` for when it can).
///
/// The program holds this (`BytecodeProgram::jit_shared`), so the code is
/// freed with it.
#[derive(Default)]
pub struct SharedJitCode {
    functions: Mutex<SharedFunctions>,
    lambdas: Mutex<SharedLambdas>,
}

type CodeByFunction = AHashMap<FunctionId, Vec<Arc<JitCompiledFunction>>>;

/// The code of `function_id` in `functions`, for a VM's own candidates.
fn shared_code_of(
    functions: &CodeByFunction,
    function_id: FunctionId,
) -> Vec<Arc<JitCompiledFunction>> {
    functions.get(&function_id).cloned().unwrap_or_default()
}

#[derive(Default)]
struct SharedFunctions {
    /// Each function's code, in the order it was published. A VM reads on
    /// from where it last stopped.
    published: Vec<(FunctionId, Arc<JitCompiledFunction>)>,
    /// The first `.0` of `published`, by function: what the VMs that start
    /// read, so that one costs the same however much code there is.
    by_function: (usize, Arc<CodeByFunction>),
}

impl SharedFunctions {
    /// All that is published, by function. Brought up to date here, not as
    /// each function is published: a VM may hold the last one.
    fn by_function(&mut self) -> Arc<CodeByFunction> {
        let (indexed, by_function) = &mut self.by_function;
        if *indexed < self.published.len() {
            let by_function = Arc::make_mut(by_function);
            for (function_id, code) in &self.published[*indexed..] {
                by_function
                    .entry(*function_id)
                    .or_default()
                    .push(Arc::clone(code));
            }
            *indexed = self.published.len();
        }
        Arc::clone(by_function)
    }
}

#[derive(Default)]
struct SharedLambdas {
    code: AHashMap<LambdaJitKey, Vec<Arc<JitCompiledFunction>>>,
    /// The structural hashes of the lambdas in `code`.
    hashes: Arc<AHashSet<u64>>,
}

/// How many functions, and how many lambdas, a program's shared code holds.
const MAX_SHARED_CODE: usize = 16_384;
/// How many versions of one lambda (by `ShareFacts`) it holds.
const MAX_SHARED_LAMBDA_VERSIONS: usize = 4;

impl SharedJitCode {
    fn of(program: &BytecodeProgram) -> Option<Arc<Self>> {
        let slot = program
            .jit_shared
            .get_or_init(|| Arc::new(SharedJitCode::default()));
        Arc::clone(slot).downcast::<SharedJitCode>().ok()
    }

    fn publish_function(&self, function_id: FunctionId, code: &Arc<JitCompiledFunction>) {
        let mut functions = self.functions.lock().unwrap_or_else(|e| e.into_inner());
        if functions.published.len() < MAX_SHARED_CODE {
            functions.published.push((function_id, Arc::clone(code)));
        }
    }

    fn publish_lambda(&self, key: &LambdaJitKey, code: &Arc<JitCompiledFunction>) {
        let mut lambdas = self.lambdas.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(versions) = lambdas.code.get_mut(key) {
            if versions.len() < MAX_SHARED_LAMBDA_VERSIONS {
                versions.push(Arc::clone(code));
            }
        } else if lambdas.code.len() < MAX_SHARED_CODE {
            lambdas.code.insert(key.clone(), vec![Arc::clone(code)]);
            Arc::make_mut(&mut lambdas.hashes).insert(key.structural_hash);
        }
    }

    fn lambda(
        &self,
        key: &LambdaJitKey,
        names: &CallNames<'_>,
    ) -> Option<Arc<JitCompiledFunction>> {
        let lambdas = self.lambdas.lock().unwrap_or_else(|e| e.into_inner());
        lambdas
            .code
            .get(key)?
            .iter()
            .find(|code| code.share.hold_for(names))
            .map(Arc::clone)
    }

    /// The structural hashes of the lambdas with code here.
    fn lambda_hashes(&self) -> Arc<AHashSet<u64>> {
        let lambdas = self.lambdas.lock().unwrap_or_else(|e| e.into_inner());
        Arc::clone(&lambdas.hashes)
    }
}

pub struct JitRuntimeState {
    pub config: JitConfig,
    pub code_memory_status: CodeMemoryStatus,
    function_count: usize,
    /// How the VM traces its calls, once one has run.
    tracing: Option<CallTracing>,
    /// Per-function profiling state, allocated sparsely only for functions
    /// actually called in this VM (avoids allocating thousands of empty
    /// profiles for hot-std/package functions on every VM startup).
    pub function_profiles: AHashMap<FunctionId, JitFunctionProfile>,
    // Compiled entries are behind `Rc` on purpose: JIT-compiled code can
    // re-enter the VM (through the thread-local VM pointer) while a compiled
    // entry is mid-call, and that reentrant execution may compile and insert
    // *new* entries. A plain borrow into these containers across the call
    // would dangle if the map rehashed / the slot moved. Callers must clone
    // the `Rc` out and drop the container borrow before invoking `call`.
    // (`Arc`: the code is shared with the other VMs that run the program.)
    //
    // Each function holds a small vec of per-signature entries so a second
    // hot signature can compile instead of interpreting forever (lookup is a
    // linear allocation-free `matches_args` scan; the vec is capped at
    // `MAX_COMPILED_SIGS_PER_FUNCTION`).
    compiled_functions: AHashMap<FunctionId, Vec<Arc<JitCompiledFunction>>>,
    lambda_profiles: AHashMap<LambdaJitKey, JitFunctionProfile>,
    compiled_lambdas: AHashMap<LambdaJitKey, Arc<JitCompiledFunction>>,
    lambda_calls: AHashMap<u64, LambdaCallCount>,
    /// The program's shared code, once attached (see `attach_shared`).
    shared: Option<Arc<SharedJitCode>>,
    /// How much of the published functions' code this VM has read.
    shared_seen: usize,
    /// What it read from the start, for `shared_candidates` to take from.
    shared_functions: Arc<CodeByFunction>,
    /// Published code this VM hasn't looked at yet, by function: for one of
    /// `shared_functions`, from the function's first call on.
    shared_candidates: CodeByFunction,
    /// How many functions have such code.
    shared_unread: usize,
    /// Lambdas that had shared code when this VM attached.
    shared_lambda_hashes: Arc<AHashSet<u64>>,
    /// Functions and lambdas this VM runs on code another VM compiled.
    shared_taken: usize,
}

/// Cap on compiled signature specializations per function.
const MAX_COMPILED_SIGS_PER_FUNCTION: usize = 4;

/// How many signatures of one function may fail to compile before no other is
/// tried.
const MAX_FAILED_SIGS_PER_FUNCTION: usize = 8;
/// Cap on distinct signatures profiled per function; signature-churning
/// functions stop being profiled (and therefore compiled) past this.
const MAX_OBSERVED_SIGNATURES: usize = 8;

impl JitRuntimeState {
    pub fn new(function_count: usize, conf: &Val) -> Self {
        Self::with_config(
            function_count,
            JitConfig::from_conf(conf),
            CodeMemoryStatus::detect(),
        )
    }

    pub(crate) fn with_config(
        function_count: usize,
        config: JitConfig,
        code_memory_status: CodeMemoryStatus,
    ) -> Self {
        Self {
            config,
            code_memory_status,
            function_count,
            tracing: None,
            function_profiles: AHashMap::new(),
            compiled_functions: AHashMap::new(),
            lambda_profiles: AHashMap::new(),
            compiled_lambdas: AHashMap::new(),
            lambda_calls: AHashMap::new(),
            shared: None,
            shared_seen: 0,
            shared_functions: Arc::default(),
            shared_candidates: AHashMap::new(),
            shared_unread: 0,
            shared_lambda_hashes: Arc::default(),
            shared_taken: 0,
        }
    }

    /// The program has this many functions from now on.
    pub(crate) fn cover_functions(&mut self, function_count: usize) {
        self.function_count = function_count;
    }

    /// How many functions and lambdas this VM runs on code another VM
    /// compiled.
    pub fn shared_taken(&self) -> usize {
        self.shared_taken
    }

    /// Join the VMs that run `program`: take the code they compiled, and
    /// give them what this one compiles.
    pub fn attach_shared(&mut self, program: &BytecodeProgram) {
        if !self.config.is_enabled()
            || !self.config.share
            || matches!(
                self.code_memory_status.availability,
                JitAvailability::Unsupported
            )
        {
            return;
        }
        let Some(shared) = SharedJitCode::of(program) else {
            return;
        };
        self.shared_lambda_hashes = shared.lambda_hashes();
        self.shared = Some(shared);
        self.read_published();
    }

    /// The VM traces its calls this way from now on. Code it compiled or took
    /// while it traced them another way goes, unless it suits this one too.
    pub fn trace_calls(&mut self, tracing: CallTracing) {
        if self
            .tracing
            .replace(tracing)
            .is_none_or(|last| last == tracing)
        {
            return;
        }
        for entries in self.compiled_functions.values_mut() {
            entries.retain(|code| code.share.suits_tracing(tracing));
        }
        // What didn't compile that way may this way.
        for profile in self.function_profiles.values_mut() {
            profile.failed_signatures.clear();
        }
        self.shared_candidates.clear();
        self.shared_seen = 0;
        self.read_published();
    }

    /// Note the code published since this VM last looked, for
    /// [`Self::adopt_shared`] to check when its function is called.
    fn read_published(&mut self) {
        let Some(shared) = &self.shared else {
            return;
        };
        let mut functions = shared.functions.lock().unwrap_or_else(|e| e.into_inner());
        if functions.published.len() == self.shared_seen {
            return;
        }
        if self.shared_seen == 0 {
            self.shared_functions = functions.by_function();
            self.shared_unread = self.shared_functions.len();
            self.shared_seen = functions.published.len();
            return;
        }
        for (function_id, code) in &functions.published[self.shared_seen..] {
            if (*function_id as usize) >= self.function_count {
                continue;
            }
            let own = self
                .compiled_functions
                .get(function_id)
                .is_some_and(|entries| entries.iter().any(|entry| Arc::ptr_eq(entry, code)));
            if !own {
                let candidates = self
                    .shared_candidates
                    .entry(*function_id)
                    .or_insert_with(|| shared_code_of(&self.shared_functions, *function_id));
                if candidates.is_empty() {
                    self.shared_unread += 1;
                }
                candidates.push(Arc::clone(code));
            }
        }
        self.shared_seen = functions.published.len();
    }

    /// Whether other VMs published code for `function_id` that this one
    /// hasn't looked at.
    #[inline]
    pub fn has_shared_candidates(&mut self, function_id: FunctionId) -> bool {
        self.shared_unread > 0
            && !self
                .shared_candidates
                .entry(function_id)
                .or_insert_with(|| shared_code_of(&self.shared_functions, function_id))
                .is_empty()
    }

    /// Take the code other VMs published for `function_id`, where what it
    /// was compiled on holds in this VM too.
    pub fn adopt_shared(&mut self, function_id: FunctionId, names: CallNames<'_>) {
        // The entry stays, empty: this VM has looked at the function's code.
        let candidates = match self.shared_candidates.get_mut(&function_id) {
            Some(candidates) if !candidates.is_empty() => mem::take(candidates),
            _ => return,
        };
        self.shared_unread -= 1;
        if (function_id as usize) >= self.function_count {
            return;
        }
        let names = names.fusing(self.config.hof_fusion_enabled());
        let entries = self.compiled_functions.entry(function_id).or_default();
        for code in candidates {
            if entries.len() >= MAX_COMPILED_SIGS_PER_FUNCTION {
                break;
            }
            if code.share.hold_for(&names)
                && !entries
                    .iter()
                    .any(|entry| entry.signature == code.signature)
            {
                entries.push(code);
                self.shared_taken += 1;
                GLOBAL_JIT_SHARED_COUNT.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// The shared code for a lambda, if this VM can run it.
    fn shared_lambda(
        &self,
        key: &LambdaJitKey,
        names: &CallNames<'_>,
    ) -> Option<Arc<JitCompiledFunction>> {
        self.shared.as_ref()?.lambda(key, names)
    }

    /// Count a call of `lambda`, and say whether to look for compiled code
    /// for it: `None` to interpret this call, or the calls already counted,
    /// which start the lambda's first per-signature profile.
    ///
    /// Call this before building the arguments [`Self::compiled_lambda`]
    /// takes. Until a lambda nears the threshold it has nothing compiled,
    /// and one that can't be compiled never will.
    pub fn admit_lambda_call(&mut self, lambda: &LambdaInfo) -> Option<u32> {
        if !self.config.is_enabled()
            || matches!(
                self.code_memory_status.availability,
                JitAvailability::Unsupported
            )
            || lambda.is_lazy_param
        {
            return None;
        }
        let threshold = self.config.threshold;
        let count = self
            .lambda_calls
            .entry(lambda_structural_hash(lambda))
            .or_default();
        if count.gave_up {
            GLOBAL_LAMBDA_JIT_FALLBACK_COUNT.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        if count.profiled {
            return Some(0);
        }
        count.calls = count.calls.saturating_add(1);
        // A lambda another VM compiled is looked up on its first call.
        if count.calls < threshold
            && !self
                .shared_lambda_hashes
                .contains(&lambda_structural_hash(lambda))
        {
            GLOBAL_LAMBDA_JIT_FALLBACK_COUNT.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        count.profiled = true;
        Some(count.calls - 1)
    }

    /// Record whether a profiled call of `lambda` found compiled code.
    fn note_lambda_outcome(&mut self, lambda: &LambdaInfo, compiled: bool) {
        if let Some(count) = self.lambda_calls.get_mut(&lambda_structural_hash(lambda)) {
            if compiled {
                count.misses = 0;
            } else {
                count.misses = count.misses.saturating_add(1);
                if count.misses >= LAMBDA_GIVE_UP_AFTER_MISSES {
                    count.gave_up = true;
                }
            }
        }
    }

    /// Count a call of a function that holds this many `instructions`.
    pub fn record_call(&mut self, function_id: u32, instructions: usize, args: &[Val]) {
        if (function_id as usize) >= self.function_count {
            return;
        }
        // Calls already covered by a compiled specialization don't need
        // profiling (allocation-free check).
        if !self.compiled_functions.is_empty()
            && self
                .compiled_functions
                .get(&function_id)
                .is_some_and(|entries| entries.iter().any(|e| e.matches_args(args)))
        {
            return;
        }
        let profile = self.function_profiles.entry(function_id).or_default();
        if profile.compile_at == 0 {
            profile.compile_at = self.config.calls_before_compiling(instructions);
        }
        if profile.do_not_jit
            || profile.observed_signatures.len() >= MAX_OBSERVED_SIGNATURES
            || profile.call_count > profile.compile_at.saturating_mul(8)
        {
            return;
        }
        profile.record_call(args);
    }

    pub fn function_profile(&self, function_id: u32) -> Option<&JitFunctionProfile> {
        self.function_profiles.get(&function_id)
    }

    pub fn has_compiled_function(&self, function_id: FunctionId) -> bool {
        !self.compiled_functions.is_empty()
            && self
                .compiled_functions
                .get(&function_id)
                .is_some_and(|entries| !entries.is_empty())
    }

    /// The result kind of each of a function's compiled signatures.
    #[cfg(test)]
    pub(crate) fn compiled_result_kinds(&self, function_id: FunctionId) -> Vec<JitValueKind> {
        self.compiled_functions
            .get(&function_id)
            .map(|entries| entries.iter().map(|entry| entry.result_kind).collect())
            .unwrap_or_default()
    }

    pub fn try_call_compiled(
        &mut self,
        function_id: FunctionId,
        args: &[Val],
    ) -> Result<Option<Val>, String> {
        match self.compiled_function(function_id, args) {
            Some(entry) => entry.try_call(args),
            None => Ok(None),
        }
    }

    /// The compiled code for calling `function_id` with `args`, if any.
    ///
    /// The `Rc` is cloned out so no borrow into `compiled_functions` is held
    /// while the code runs: it can re-enter this VM and change the JIT state
    /// (e.g. compile another function).
    pub fn compiled_function(
        &mut self,
        function_id: FunctionId,
        args: &[Val],
    ) -> Option<Arc<JitCompiledFunction>> {
        if self.compiled_functions.is_empty() {
            return None;
        }
        let entries = self.compiled_functions.get(&function_id)?;
        if entries.is_empty() || TailExit::interprets(function_id) {
            return None;
        }
        if let Some(entry) = entries
            .iter()
            .find(|entry| entry.matches_args(args))
            .map(Arc::clone)
        {
            return Some(entry);
        }
        if (function_id as usize) < self.function_count {
            let profile = self.function_profiles.entry(function_id).or_default();
            profile.guard_failures = profile.guard_failures.saturating_add(1);
        }
        None
    }

    pub fn should_compile_now(&self, function_id: FunctionId, args: &[Val]) -> bool {
        if !self.config.is_enabled() {
            return false;
        }
        if matches!(
            self.code_memory_status.availability,
            JitAvailability::Unsupported
        ) {
            return false;
        }

        let Some(profile) = self.function_profiles.get(&function_id) else {
            return false;
        };
        if profile.do_not_jit || profile.failed_signatures.len() >= MAX_FAILED_SIGS_PER_FUNCTION {
            return false;
        }
        let entries = self
            .compiled_functions
            .get(&function_id)
            .map(|v| v.as_slice())
            .unwrap_or(&[]);
        // Already covered by an existing specialization, or at the cap.
        if entries.len() >= MAX_COMPILED_SIGS_PER_FUNCTION
            || entries.iter().any(|e| e.matches_args(args))
        {
            return false;
        }

        if profile.call_count < profile.compile_at {
            return false;
        }
        let current_sig = TypeSig::from_args(args);
        profile.stable_signature.as_ref() == Some(&current_sig)
            && !profile.failed_signatures.contains(&current_sig)
    }

    pub fn compile_function(
        &mut self,
        program: &BytecodeProgram,
        function_id: FunctionId,
        function_info: &FunctionInfo,
        args: &[Val],
        names: CallNames<'_>,
    ) -> Result<(), String> {
        let start = std::time::Instant::now();
        let signature = TypeSig::from_args(args);
        // Another VM may have compiled it since this one last looked.
        self.read_published();
        if self.has_shared_candidates(function_id) {
            self.adopt_shared(function_id, names);
            if self
                .compiled_functions
                .get(&function_id)
                .is_some_and(|entries| entries.iter().any(|entry| entry.matches_args(args)))
            {
                return Ok(());
            }
        }
        tracing::trace!(
            "[JIT-BC] '{}' (id={}) sig={:?} body:\n{}",
            function_info.name,
            function_id,
            signature,
            function_info
                .instructions
                .iter()
                .enumerate()
                .map(|(i, inst)| format!("  [{:3}] {:?}", i, inst))
                .collect::<Vec<_>>()
                .join("\n")
        );
        let compiled = match compile_supported_function(
            program,
            function_id,
            function_info,
            &signature,
            names.fusing(self.config.hof_fusion_enabled()),
        ) {
            Ok(compiled) => compiled,
            Err(err) => {
                self.note_compile_failure(&err);
                if is_retryable_jit_bailout(&err) && (function_id as usize) < self.function_count {
                    self.function_profiles
                        .entry(function_id)
                        .or_default()
                        .failed_signatures
                        .insert(signature);
                }
                return Err(err);
            }
        };

        let compiled = Arc::new(compiled);
        if let Some(shared) = &self.shared {
            shared.publish_function(function_id, &compiled);
        }
        if (function_id as usize) < self.function_count {
            self.compiled_functions
                .entry(function_id)
                .or_default()
                .push(compiled);
        }
        GLOBAL_JIT_COMPILE_COUNT.fetch_add(1, Ordering::Relaxed);

        if (function_id as usize) < self.function_count {
            let profile = self.function_profiles.entry(function_id).or_default();
            profile.cumulative_compile_time_ms = profile
                .cumulative_compile_time_ms
                .saturating_add(start.elapsed().as_millis() as u64);
        }

        Ok(())
    }

    pub fn try_call_compiled_lambda(
        &mut self,
        program: &BytecodeProgram,
        lambda: &LambdaInfo,
        args: &[Val],
        captures: &[Val],
        names: CallNames<'_>,
    ) -> Result<Option<Val>, String> {
        match self.compiled_lambda(program, lambda, args, captures, 0, names)? {
            Some((compiled, effective_args)) => call_compiled_lambda(&compiled, &effective_args),
            None => Ok(None),
        }
    }

    /// The compiled code for calling `lambda`, compiled once the lambda is
    /// hot, with the arguments it takes: its captures, then `args`.
    ///
    /// `prior_calls` is what [`Self::admit_lambda_call`] returned: the calls
    /// counted before this lambda had a profile of its own.
    pub fn compiled_lambda(
        &mut self,
        program: &BytecodeProgram,
        lambda: &LambdaInfo,
        args: &[Val],
        captures: &[Val],
        prior_calls: u32,
        names: CallNames<'_>,
    ) -> Result<Option<CompiledLambdaCall>, String> {
        if !self.config.is_enabled()
            || matches!(
                self.code_memory_status.availability,
                JitAvailability::Unsupported
            )
            || lambda.is_lazy_param
        {
            GLOBAL_LAMBDA_JIT_FALLBACK_COUNT.fetch_add(1, Ordering::Relaxed);
            return Ok(None);
        }

        let mut effective_args = Vec::with_capacity(args.len() + captures.len());
        effective_args.extend_from_slice(captures);
        effective_args.extend_from_slice(args);
        let signature = TypeSig::from_args(&effective_args);
        let key = LambdaJitKey::new(lambda, args, captures);

        // Clone the Arc out so no borrow into `compiled_lambdas` is held while
        // the compiled code runs: the JIT'd lambda can re-enter the VM, which
        // may compile and insert new lambdas, rehashing the map and moving its
        // entries out from under a held reference.
        if let Some(compiled) = self.compiled_lambdas.get(&key).map(Arc::clone) {
            if compiled.matches_args(&effective_args) {
                self.note_lambda_outcome(lambda, true);
                return Ok(Some((compiled, effective_args)));
            }

            if let Some(profile) = self.lambda_profiles.get_mut(&key) {
                profile.guard_failures = profile.guard_failures.saturating_add(1);
            }
        }

        // Code another VM running this program compiled for the lambda,
        // looked for when this VM first meets it.
        let names = names.fusing(self.config.hof_fusion_enabled());
        if !self.lambda_profiles.contains_key(&key)
            && let Some(compiled) = self.take_shared_lambda(&key, &names, &effective_args)
        {
            self.note_lambda_outcome(lambda, true);
            return Ok(Some((compiled, effective_args)));
        }

        let profile = self.lambda_profiles.entry(key.clone()).or_default();
        if profile.do_not_jit || profile.call_count > self.config.threshold {
            GLOBAL_LAMBDA_JIT_FALLBACK_COUNT.fetch_add(1, Ordering::Relaxed);
            self.note_lambda_outcome(lambda, false);
            return Ok(None);
        }
        if profile.call_count == 0 {
            profile.call_count = prior_calls;
        }
        profile.record_call(&effective_args);

        if profile.call_count < self.config.threshold
            || profile.stable_signature.as_ref() != Some(&signature)
        {
            GLOBAL_LAMBDA_JIT_FALLBACK_COUNT.fetch_add(1, Ordering::Relaxed);
            return Ok(None);
        }

        // Or compiled it while this VM was counting its calls.
        if let Some(compiled) = self.take_shared_lambda(&key, &names, &effective_args) {
            self.note_lambda_outcome(lambda, true);
            return Ok(Some((compiled, effective_args)));
        }

        let (function_info, synthetic_program) =
            synthetic_function_info_from_lambda(program, lambda, captures, effective_args.len())?;
        let start = std::time::Instant::now();
        match compile_supported_function(
            &synthetic_program,
            u32::MAX,
            &function_info,
            &signature,
            names,
        ) {
            Ok(compiled) => {
                GLOBAL_JIT_COMPILE_COUNT.fetch_add(1, Ordering::Relaxed);
                if let Some(profile) = self.lambda_profiles.get_mut(&key) {
                    profile.cumulative_compile_time_ms = profile
                        .cumulative_compile_time_ms
                        .saturating_add(start.elapsed().as_millis() as u64);
                }
                // Keep our own Arc for the call; the map's clone can move
                // freely if reentrant compilation rehashes the map.
                let compiled = Arc::new(compiled);
                if let Some(shared) = &self.shared {
                    shared.publish_lambda(&key, &compiled);
                }
                self.compiled_lambdas
                    .insert(key.clone(), Arc::clone(&compiled));
                self.note_lambda_outcome(lambda, true);
                Ok(Some((compiled, effective_args)))
            }
            Err(err) => {
                self.note_compile_failure(&err);
                tracing::debug!(
                    "[JIT] lambda compilation skipped (reason={}): {}",
                    jit_bailout_reason(&err),
                    err
                );
                increment_jit_bailout_count();
                if !is_retryable_jit_bailout(&err)
                    && let Some(profile) = self.lambda_profiles.get_mut(&key)
                {
                    profile.do_not_jit = true;
                }
                GLOBAL_LAMBDA_JIT_FALLBACK_COUNT.fetch_add(1, Ordering::Relaxed);
                Ok(None)
            }
        }
    }

    /// The shared code for the lambda `key` that takes `effective_args`,
    /// now this VM's too.
    fn take_shared_lambda(
        &mut self,
        key: &LambdaJitKey,
        names: &CallNames<'_>,
        effective_args: &[Val],
    ) -> Option<Arc<JitCompiledFunction>> {
        let compiled = self.shared_lambda(key, names)?;
        if !compiled.matches_args(effective_args) {
            return None;
        }
        self.compiled_lambdas
            .insert(key.clone(), Arc::clone(&compiled));
        self.shared_taken += 1;
        GLOBAL_JIT_SHARED_COUNT.fetch_add(1, Ordering::Relaxed);
        Some(compiled)
    }

    /// After a compile failed with `err`: code that couldn't be finalized
    /// means none can be, so this VM compiles nothing more.
    fn note_compile_failure(&mut self, err: &str) {
        if jit_bailout_reason(err) == FINALIZE_BAILOUT {
            tracing::warn!("[JIT] disabled: {}", err);
            self.code_memory_status = CodeMemoryStatus::unavailable(err.to_string());
        }
    }

    pub fn mark_do_not_jit(&mut self, function_id: FunctionId) {
        if (function_id as usize) < self.function_count {
            self.function_profiles
                .entry(function_id)
                .or_default()
                .do_not_jit = true;
        }
    }
}

/// A compiled lambda and the arguments it takes: its captures, then the call's.
pub type CompiledLambdaCall = (Arc<JitCompiledFunction>, Vec<Val>);

/// Run a compiled lambda, counting the call in the JIT stats.
/// [`call_compiled_lambda`] with arguments the caller gives up (see
/// [`JitCompiledFunction::call_owned`]). The caller has checked
/// [`JitCompiledFunction::can_start`].
pub fn call_compiled_lambda_owned(
    compiled: &JitCompiledFunction,
    effective_args: Vec<Val>,
) -> Result<Val, String> {
    let result = compiled.call_owned(effective_args);
    if result.is_ok() {
        GLOBAL_LAMBDA_JIT_CALL_COUNT.fetch_add(1, Ordering::Relaxed);
    }
    result
}

pub fn call_compiled_lambda(
    compiled: &JitCompiledFunction,
    effective_args: &[Val],
) -> Result<Option<Val>, String> {
    let result = compiled.try_call(effective_args);
    match result {
        Ok(Some(_)) => GLOBAL_LAMBDA_JIT_CALL_COUNT.fetch_add(1, Ordering::Relaxed),
        Ok(None) => GLOBAL_LAMBDA_JIT_FALLBACK_COUNT.fetch_add(1, Ordering::Relaxed),
        Err(_) => 0,
    };
    result
}

pub fn global_jit_compile_count() -> usize {
    GLOBAL_JIT_COMPILE_COUNT.load(Ordering::Relaxed)
}

pub fn global_jit_bailout_count() -> usize {
    GLOBAL_JIT_BAILOUT_COUNT.load(Ordering::Relaxed)
}

pub fn increment_jit_bailout_count() {
    GLOBAL_JIT_BAILOUT_COUNT.fetch_add(1, Ordering::Relaxed);
}

pub fn increment_lambda_fallback_count() {
    GLOBAL_LAMBDA_JIT_FALLBACK_COUNT.fetch_add(1, Ordering::Relaxed);
}

pub fn increment_lambda_interpreter_call_count() {
    GLOBAL_LAMBDA_INTERPRETER_CALL_COUNT.fetch_add(1, Ordering::Relaxed);
}

/// The most bytecode instructions a function the JIT compiles may have.
/// Cranelift's register allocation takes memory that grows with the square
/// of a function's size: a 5,000-arm match (40,000 instructions) took 2 GB to
/// compile. The interpreter runs larger functions.
const MAX_JIT_FUNCTION_INSTRUCTIONS: usize = 4096;

/// The most Cranelift instructions a compile may hand to code generation, which
/// takes the time and memory. A function gets a few of them per bytecode
/// instruction, so this stops only a body whose code grows out of proportion.
const MAX_JIT_IR_INSTRUCTIONS: usize = 200_000;

/// How many values a body's exits may release in code of their own, all exits
/// together, before the body is compiled again with exits that share it (see
/// [`Frame`]). That keeps every value in the stack frame, which makes
/// arithmetic a little slower, so a body with cheap exits doesn't.
const MAX_INLINE_RELEASES: usize = 512;

/// The bailout reason of a compile that stopped at [`MAX_INLINE_RELEASES`].
const SHARE_EXITS_BAILOUT: &str = "share_exits";

/// The bailout reason of a compile that panicked.
const PANIC_BAILOUT: &str = "panic";

#[cfg(test)]
thread_local! {
    /// Overrides [`MAX_INLINE_RELEASES`] on this thread, so a test can compile
    /// one body both ways.
    static MAX_INLINE_RELEASES_FOR_TEST: Cell<usize> = const { Cell::new(MAX_INLINE_RELEASES) };
    /// The IR instructions of the last function compiled on this thread.
    static EMITTED_IR_FOR_TEST: Cell<usize> = const { Cell::new(0) };
}

fn max_inline_releases() -> usize {
    #[cfg(test)]
    return MAX_INLINE_RELEASES_FOR_TEST.with(Cell::get);
    #[cfg(not(test))]
    MAX_INLINE_RELEASES
}

/// The bailout reason of a function over [`MAX_JIT_FUNCTION_INSTRUCTIONS`].
const FUNCTION_SIZE_BAILOUT: &str = "function_size";

/// The bailout reason of a compile whose code could not be finalized: the
/// platform won't run code this process makes, so every compile would fail.
const FINALIZE_BAILOUT: &str = "finalize";

#[cfg(test)]
thread_local! {
    /// Makes finalizing compiled code panic on this thread, as it does on a
    /// Linux AArch64 host that denies membarrier.
    static FAIL_FINALIZE_FOR_TEST: Cell<bool> = const { Cell::new(false) };
}

pub fn jit_bailout_reason(error: &str) -> &str {
    error
        .split_once(':')
        .map(|(reason, _)| reason)
        .unwrap_or("compile-error")
}

/// Whether a function that failed to compile for one signature may compile for
/// another. It can but for two reasons that have nothing to do with the
/// arguments' types: most of what the emitter refuses is an operation on the
/// kinds one signature gives, such as `add` on the Null a leaf call passes.
pub fn is_retryable_jit_bailout(error: &str) -> bool {
    !matches!(
        jit_bailout_reason(error),
        FUNCTION_SIZE_BAILOUT | FINALIZE_BAILOUT
    )
}

/// Whether a thunk, or one nested in it, calls `function_id`.
fn thunk_calls_function(
    program: &BytecodeProgram,
    function_id: FunctionId,
    thunk: &crate::lang::bytecode::LambdaInfo,
    scope: CallScope<'_>,
) -> bool {
    program
        .lambda_bodies(thunk)
        .any(|body| body_calls_function(program, function_id, body, scope))
}

/// Whether `instructions`, or a thunk nested in them, call `function_id`.
fn body_calls_function(
    program: &BytecodeProgram,
    function_id: FunctionId,
    instructions: &[Instruction],
    scope: CallScope<'_>,
) -> bool {
    let mut bodies: Vec<&[Instruction]> = vec![instructions];
    let mut seen = 0usize;
    while let Some(body) = bodies.pop() {
        seen += 1;
        if seen > 256 {
            return true;
        }
        for (ip, inst) in body.iter().enumerate() {
            match inst {
                Instruction::CallUserFunction {
                    function_id: callee,
                    ..
                }
                | Instruction::TailCall {
                    function_id: callee,
                    ..
                } if *callee == function_id => return true,
                Instruction::Call {
                    function,
                    args_count,
                    ..
                } => {
                    let callee = resolve_const_function_name(body, program, ip, *function)
                        .and_then(|name| scope.resolve(program, &name, *args_count));
                    if callee == Some(function_id as usize) {
                        return true;
                    }
                }
                Instruction::LoadConst { constant, .. } => {
                    if let Some(Constant::Val(Val::Box(boxed))) =
                        program.constants.get(*constant as usize)
                        && let Some(lambda) = boxed
                            .as_any()
                            .downcast_ref::<crate::lang::bytecode::LambdaInfo>()
                    {
                        bodies.extend(program.lambda_bodies(lambda));
                    }
                }
                _ => {}
            }
        }
    }
    false
}

/// The lambdas and lazy arguments `instructions` make.
fn made_lambdas<'a>(
    program: &'a BytecodeProgram,
    instructions: &'a [Instruction],
) -> impl Iterator<Item = &'a LambdaInfo> + 'a {
    instructions.iter().filter_map(|inst| match inst {
        Instruction::LoadConst { constant, .. } => {
            match program.constants.get(*constant as usize) {
                Some(Constant::Val(Val::Box(boxed))) => boxed.as_any().downcast_ref(),
                _ => None,
            }
        }
        _ => None,
    })
}

/// Whether running `function` does nothing but compute: arithmetic, tests,
/// branches and calls to itself. Nothing in it can be observed but its result,
/// and it halts only on an Err of its own arithmetic or checks.
fn only_computes(
    program: &BytecodeProgram,
    function_id: FunctionId,
    function_info: &FunctionInfo,
    scope: CallScope<'_>,
) -> bool {
    let mut names: AHashSet<&str> = function_info
        .param_names
        .iter()
        .map(String::as_str)
        .collect();
    let mut bodies: Vec<&[Instruction]> = vec![&function_info.instructions];
    let mut next = 0;
    while let Some(&body) = bodies.get(next) {
        next += 1;
        names.extend(body.iter().filter_map(|inst| match inst {
            Instruction::StoreVar { var_name, .. } => constant_string(program, *var_name).ok(),
            _ => None,
        }));
        bodies.extend(made_lambdas(program, body).map(|lambda| lambda.instructions.as_slice()));
        if bodies.len() > 256 {
            return false;
        }
    }
    let quiet_callee = |id: usize| {
        id == function_id as usize
            || program
                .functions
                .get(id)
                .is_some_and(is_known_lazy_branch_selector)
    };
    bodies.iter().all(|body| {
        body.iter().enumerate().all(|(ip, inst)| match inst {
            Instruction::LoadConst { .. }
            | Instruction::Move { .. }
            | Instruction::StoreVar { .. }
            | Instruction::Add { .. }
            | Instruction::Sub { .. }
            | Instruction::Mul { .. }
            | Instruction::Eq { .. }
            | Instruction::Lt { .. }
            | Instruction::Gt { .. }
            | Instruction::BeginFlow { .. }
            | Instruction::EndFlow { .. }
            | Instruction::CondBranchStart { .. }
            | Instruction::CondBranchEnd { .. }
            | Instruction::EnterScope { .. }
            | Instruction::ExitScope
            | Instruction::Pipe { .. }
            | Instruction::ProvenArgs { .. }
            | Instruction::ReturnIfErr { .. }
            | Instruction::Return { .. }
            // A `where` predicate is pure.
            | Instruction::CheckParam { .. }
            | Instruction::CheckConstraint { .. } => true,
            // Any other name is looked up when it runs, which can run code.
            Instruction::LoadVar { var_name, .. } => {
                constant_string(program, *var_name).is_ok_and(|name| names.contains(name))
            }
            Instruction::CallUserFunction { function_id, .. }
            | Instruction::TailCall { function_id, .. } => quiet_callee(*function_id as usize),
            Instruction::Call {
                function,
                args_count,
                ..
            } => resolve_const_function_name(body, program, ip, *function).is_some_and(|name| {
                // A call through a binding runs what it holds.
                if names.contains(name.as_str()) {
                    return false;
                }
                match known_core_call(&name) {
                    Some(core) => !matches!(core, KnownCoreCall::Call | KnownCoreCall::Apply),
                    None => scope
                        .resolve(program, &name, *args_count)
                        .is_some_and(quiet_callee),
                }
            }),
            _ => false,
        })
    })
}

/// The function that gives a variable's metadata.
const META_GET: &str = "::hot::meta/get";

/// Whether this function, or a lambda it creates, calls a function that reads
/// one of its locals by name. A local function such as hot-ai's `item-text`
/// in `fit` does: called directly, it finds the values it captured in its
/// caller's scope, and compiled code doesn't keep its locals in the VM. So
/// does one this body holds by reference: a call through the reference
/// reads the same frame. `::hot::meta/get` reads the local it is given by
/// name, and the meta written on it.
fn calls_read_caller_locals(
    program: &BytecodeProgram,
    function_id: FunctionId,
    function_info: &FunctionInfo,
) -> bool {
    let names = |instructions: &[Instruction], store: bool| -> AHashSet<String> {
        instructions
            .iter()
            .filter_map(|inst| match inst {
                Instruction::StoreVar { var_name, .. } if store => Some(*var_name),
                Instruction::LoadVar { var_name, .. } if !store => Some(*var_name),
                _ => None,
            })
            .filter_map(|name| constant_string(program, name).ok().map(str::to_string))
            .collect()
    };
    let locals = names(&function_info.instructions, true);
    if locals.is_empty() {
        return false;
    }
    let reads_locals = |callee: &FunctionInfo| {
        let own = names(&callee.instructions, true);
        names(&callee.instructions, false).iter().any(|name| {
            locals.contains(name) && !own.contains(name) && !callee.param_names.contains(name)
        })
    };
    let mut bodies: Vec<&[Instruction]> = vec![&function_info.instructions];
    let mut seen = 0usize;
    while let Some(body) = bodies.pop() {
        seen += 1;
        if seen > 256 {
            return true;
        }
        for inst in body {
            match inst {
                Instruction::LoadConst { constant, .. }
                    if constant_string(program, *constant).is_ok_and(|name| name == META_GET) =>
                {
                    return true;
                }
                Instruction::LoadConst { constant, .. } => {
                    if let Some(Constant::Val(Val::Box(boxed))) =
                        program.constants.get(*constant as usize)
                        && let Some(lambda) = boxed
                            .as_any()
                            .downcast_ref::<crate::lang::bytecode::LambdaInfo>()
                    {
                        bodies.extend(program.lambda_bodies(lambda));
                    }
                }
                Instruction::CallUserFunction {
                    function_id: callee_id,
                    ..
                } if *callee_id != function_id => {
                    let Some(callee) = program.functions.get(*callee_id as usize) else {
                        continue;
                    };
                    if callee.name == META_GET || reads_locals(callee) {
                        return true;
                    }
                }
                // A reference to a function or constructor declared in a
                // body, loaded where it has no closure yet.
                Instruction::LoadFunctionRef { function_name, .. } => {
                    let Ok(name) = constant_string(program, *function_name) else {
                        continue;
                    };
                    if name == META_GET {
                        return true;
                    }
                    if crate::lang::compiler::local_names::is_local_name(name)
                        && program.functions.iter().enumerate().any(|(id, callee)| {
                            id != function_id as usize
                                && callee.name == name
                                && reads_locals(callee)
                        })
                    {
                        return true;
                    }
                }
                _ => {}
            }
        }
    }
    false
}

/// Whether this body makes a closure and then declares a function or type
/// the closure's code reaches. The closure finds the declaration in the
/// call's record of its declarations (`bytecode::Family`), which the VM
/// fills as the call binds them in its frame; compiled code keeps its
/// bindings to itself, so such a body runs interpreted.
fn declares_after_closure(program: &BytecodeProgram, instructions: &[Instruction]) -> bool {
    let mut reached: Vec<&str> = Vec::new();
    for inst in instructions {
        match inst {
            Instruction::LoadConst { constant, .. } => {
                if let Some(Constant::Val(Val::Box(boxed))) =
                    program.constants.get(*constant as usize)
                    && let Some(lambda) = boxed
                        .as_any()
                        .downcast_ref::<crate::lang::bytecode::LambdaInfo>()
                {
                    // A function's own name is not ahead of it.
                    let own = lambda
                        .overloads
                        .as_deref()
                        .and_then(|name| name.rsplit_once('/'))
                        .map(|(_, own)| own);
                    reached.extend(
                        lambda
                            .capture_vars
                            .iter()
                            .map(String::as_str)
                            .filter(|name| {
                                crate::lang::compiler::local_names::is_local_name(name)
                                    && Some(*name) != own
                            }),
                    );
                }
            }
            Instruction::StoreVar { var_name, .. }
                if !reached.is_empty()
                    && constant_string(program, *var_name)
                        .is_ok_and(|name| reached.contains(&name)) =>
            {
                return true;
            }
            _ => {}
        }
    }
    false
}

/// Whether a lambda that captures nothing can still read the frames it was
/// created in when it runs, and so must be created with a link to them
/// (`LambdaInfo::defining_frame`) rather than used as the constant it is.
///
/// It can when it, or a lambda it creates in turn, calls a function defined
/// in another function's body (which reads the names it doesn't bind from
/// the frames below it), or reads a name it neither binds nor captures that
/// its definer may bind. `definer_nested` is whether the definer is itself
/// a lambda or a local function, whose own definers' names reach here too.
/// `definer_binds` says how the definer's body binds a name, if it does.
///
/// An `Err` when the lambda reads, without capturing it, a local the
/// definer's compiled code keeps out of the VM's frames: the lambda could
/// not find it there, so the definer is left to the interpreter.
fn lambda_reads_definer_frame(
    program: &BytecodeProgram,
    lambda: &crate::lang::bytecode::LambdaInfo,
    definer_nested: bool,
    definer_binds: &dyn Fn(&str) -> Option<DefinerBinding>,
) -> Result<bool, String> {
    use crate::lang::bytecode::LambdaInfo;
    // Each body with the names bound by it and by the bodies around it.
    let mut bodies: Vec<(&LambdaInfo, Vec<&str>)> = vec![(lambda, Vec::new())];
    let mut seen = 0usize;
    let mut reads_frame = false;
    while let Some((body, outer_bound)) = bodies.pop() {
        seen += 1;
        if seen > 64 {
            return Ok(true);
        }
        let mut sigs: Vec<(&[String], &[Instruction])> =
            vec![(&body.parameters, &body.instructions)];
        if let Some(name) = body.overloads.as_deref() {
            let matched: Vec<_> = program
                .functions
                .iter()
                .filter(|f| f.name == name)
                .collect();
            if matched.len() > 1 {
                reads_frame = true;
            }
            for func in matched {
                sigs.push((&func.param_names, &func.instructions));
            }
        }
        for (params, instructions) in sigs {
            let mut bound = outer_bound.clone();
            bound.extend(params.iter().map(String::as_str));
            bound.extend(body.capture_vars.iter().map(String::as_str));
            for inst in instructions {
                if let Instruction::StoreVar { var_name, .. } = inst
                    && let Ok(name) = constant_string(program, *var_name)
                {
                    bound.push(name);
                }
            }
            for inst in instructions {
                match inst {
                    Instruction::CallUserFunction { function_id, .. }
                    | Instruction::TailCall { function_id, .. }
                        if program.local_functions.contains(function_id) =>
                    {
                        reads_frame = true;
                    }
                    Instruction::LoadVar { var_name, .. }
                    | Instruction::LoadVarOrDefault { var_name, .. }
                    | Instruction::LoadScoped { var_name, .. }
                    | Instruction::CaptureVar { var_name, .. } => {
                        let Ok(name) = constant_string(program, *var_name) else {
                            reads_frame = true;
                            continue;
                        };
                        if bound.contains(&name) {
                            continue;
                        }
                        match definer_binds(name) {
                            Some(DefinerBinding::Local) => {
                                return Err(format!(
                                    "JIT uncaptured read: a lambda reads '{name}', a local of the body that creates it, without capturing it"
                                ));
                            }
                            Some(DefinerBinding::InFrame) => reads_frame = true,
                            None if definer_nested => reads_frame = true,
                            None => {}
                        }
                    }
                    Instruction::LoadConst { constant, .. } => {
                        match program.constants.get(*constant as usize) {
                            Some(Constant::Val(Val::Box(boxed))) => {
                                if let Some(nested) = boxed.as_any().downcast_ref::<LambdaInfo>() {
                                    bodies.push((nested, bound.clone()));
                                }
                            }
                            // A call through a bare name calls a binding of
                            // that name before any function.
                            _ if constant_string(program, *constant).is_ok_and(|name| {
                                !bound.contains(&name) && definer_binds(name).is_some()
                            }) =>
                            {
                                reads_frame = true;
                            }
                            _ => {}
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    Ok(reads_frame)
}

/// How the body compiled code is made from binds a name.
#[derive(Clone, Copy, PartialEq)]
enum DefinerBinding {
    /// A parameter or a capture: in the frame the VM holds for the call.
    InFrame,
    /// A local, which compiled code keeps in a register of its own.
    Local,
}

/// Whether `instructions` name `name`, which the instruction at `bound`
/// binds inside a scope, anywhere outside that scope: a read, a capture by a
/// lambda, a call through the bare name or another binding. Also true when
/// the scope's bounds aren't both in `instructions`.
fn named_outside_scope(
    program: &BytecodeProgram,
    instructions: &[Instruction],
    bound: usize,
    name: &str,
) -> bool {
    let mut depth = 0usize;
    let mut enter = None;
    for (ip, inst) in instructions.iter().enumerate().take(bound).rev() {
        match inst {
            Instruction::ExitScope => depth += 1,
            Instruction::EnterScope { .. } if depth == 0 => {
                enter = Some(ip);
                break;
            }
            Instruction::EnterScope { .. } => depth -= 1,
            _ => {}
        }
    }
    let mut depth = 0usize;
    let mut exit = None;
    for (ip, inst) in instructions.iter().enumerate().skip(bound + 1) {
        match inst {
            Instruction::EnterScope { .. } => depth += 1,
            Instruction::ExitScope if depth == 0 => {
                exit = Some(ip);
                break;
            }
            Instruction::ExitScope => depth -= 1,
            _ => {}
        }
    }
    let (Some(enter), Some(exit)) = (enter, exit) else {
        return true;
    };
    let is_name = |constant: u32| constant_string(program, constant).is_ok_and(|s| s == name);
    let holds_name = |text: &str| {
        text == name
            || text
                .rsplit_once('/')
                .is_some_and(|(_, local)| local == name)
    };
    instructions.iter().enumerate().any(|(ip, inst)| {
        if (enter..=exit).contains(&ip) {
            return false;
        }
        match inst {
            Instruction::LoadVar { var_name, .. }
            | Instruction::LoadVarOrDefault { var_name, .. }
            | Instruction::StoreVar { var_name, .. }
            | Instruction::LoadScoped { var_name, .. }
            | Instruction::StoreScoped { var_name, .. }
            | Instruction::DeferredVarExpr { var_name, .. }
            | Instruction::CaptureVar { var_name, .. } => is_name(*var_name),
            Instruction::LoadFunctionRef { function_name, .. } => {
                constant_string(program, *function_name).is_ok_and(holds_name)
            }
            Instruction::LoadConst { constant, .. } => {
                match program.constants.get(*constant as usize) {
                    Some(Constant::Val(Val::Box(boxed))) => boxed
                        .as_any()
                        .downcast_ref::<crate::lang::bytecode::LambdaInfo>()
                        .is_some_and(|lambda| lambda.capture_vars.iter().any(|c| c == name)),
                    _ => constant_string(program, *constant).is_ok_and(holds_name),
                }
            }
            _ => false,
        }
    })
}

/// Whether `instructions` bind the variable `name`.
fn body_binds(program: &BytecodeProgram, instructions: &[Instruction], name: &str) -> bool {
    instructions.iter().any(|inst| {
        matches!(inst, Instruction::StoreVar { var_name, .. }
            if constant_string(program, *var_name).is_ok_and(|bound| bound == name))
    })
}

/// The name of a bare call in this body, or in a lambda it creates, to a core
/// function the emitter compiles inline, where the name reaches another
/// function: a binding in the namespace or a project core function.
fn shadowed_native_call(
    program: &BytecodeProgram,
    function_info: &FunctionInfo,
    scope: CallScope<'_>,
) -> Option<String> {
    let mut bodies: Vec<&[Instruction]> = vec![&function_info.instructions];
    let mut seen_lambdas: AHashSet<u32> = AHashSet::new();
    while let Some(body) = bodies.pop() {
        for (ip, inst) in body.iter().enumerate() {
            match inst {
                Instruction::Call { function, .. } => {
                    if let Some(name) = resolve_const_function_name(body, program, ip, *function)
                        && known_core_call(&name).is_some()
                        && scope.shadows_native(&name)
                    {
                        return Some(name);
                    }
                }
                Instruction::LoadConst { constant, .. } if seen_lambdas.insert(*constant) => {
                    if let Some(Constant::Val(Val::Box(boxed))) =
                        program.constants.get(*constant as usize)
                        && let Some(lambda) = boxed
                            .as_any()
                            .downcast_ref::<crate::lang::bytecode::LambdaInfo>()
                    {
                        bodies.extend(program.lambda_bodies(lambda));
                    }
                }
                _ => {}
            }
        }
    }
    None
}

fn unsupported_jit_bailout(reason: &'static str, message: impl Into<String>) -> String {
    format!("unsupported.{}: {}", reason, message.into())
}

/// The bailout reason of a compile that would have to read a register as two
/// kinds of value.
const KIND_BAILOUT: &str = "unsupported.value_kinds";

/// A register would hold one kind of value on one path and another on
/// another, or a raw one where only an owned value can say what happened. The
/// compile starts over with owned values in such places (see
/// [`ReturnPrediction`]); what still doesn't fit stays interpreted, for these
/// argument types only.
fn kind_bailout(message: impl std::fmt::Display) -> String {
    format!("{KIND_BAILOUT}: JIT {message}")
}

/// What a compile attempt assumes about the body's results.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ReturnPrediction {
    /// The kind self-calls read their result as.
    kind: Option<JitValueKind>,
    /// Return every result boxed, whatever kind it has.
    box_returns: bool,
    /// Box the arms' results of every flow.
    box_flows: bool,
}

impl ReturnPrediction {
    fn raw(kind: Option<JitValueKind>) -> Self {
        Self {
            kind,
            box_returns: false,
            box_flows: false,
        }
    }

    /// Every result an owned value: slower code, in which no two kinds meet.
    const BOXED: Self = Self {
        kind: Some(JitValueKind::OwnedVal),
        box_returns: true,
        box_flows: true,
    };
}

pub struct JitStats {
    pub compilations: usize,
    /// Compiled code taken from another VM running the same program.
    pub shared: usize,
    pub bailouts: usize,
    pub lambda_interpreter_calls: usize,
    pub lambda_jit_calls: usize,
    pub lambda_jit_fallbacks: usize,
}

pub fn global_jit_stats() -> JitStats {
    JitStats {
        compilations: GLOBAL_JIT_COMPILE_COUNT.load(Ordering::Relaxed),
        shared: GLOBAL_JIT_SHARED_COUNT.load(Ordering::Relaxed),
        bailouts: GLOBAL_JIT_BAILOUT_COUNT.load(Ordering::Relaxed),
        lambda_interpreter_calls: GLOBAL_LAMBDA_INTERPRETER_CALL_COUNT.load(Ordering::Relaxed),
        lambda_jit_calls: GLOBAL_LAMBDA_JIT_CALL_COUNT.load(Ordering::Relaxed),
        lambda_jit_fallbacks: GLOBAL_LAMBDA_JIT_FALLBACK_COUNT.load(Ordering::Relaxed),
    }
}

pub fn log_jit_stats_summary() {
    let stats = global_jit_stats();
    if stats.compilations > 0
        || stats.bailouts > 0
        || stats.lambda_interpreter_calls > 0
        || stats.lambda_jit_calls > 0
        || stats.lambda_jit_fallbacks > 0
    {
        tracing::debug!(
            "[JIT] stats: {} compiled, {} shared, {} bailed out, lambda: {} jitted, {} interpreted, {} fallback probes",
            stats.compilations,
            stats.shared,
            stats.bailouts,
            stats.lambda_jit_calls,
            stats.lambda_interpreter_calls,
            stats.lambda_jit_fallbacks
        );
    }
}

impl TypeSig {
    /// Encode `args` into the raw JIT ABI buffer. `layout` is the compile-time
    /// `AbiLayout` cached on the compiled entry; callers must have verified the
    /// signature with `matches_args` first (checked again in debug builds).
    fn encode_args(
        &self,
        args: &[Val],
        layout: &AbiLayout,
        words: &mut [u64],
    ) -> Result<(), String> {
        debug_assert!(
            self.arity as usize == args.len()
                && self
                    .args
                    .iter()
                    .zip(args.iter())
                    .all(|(tag, val)| tag.matches_val(val)),
            "JIT type guard mismatch"
        );

        debug_assert_eq!(words.len(), layout.word_len());

        for (idx, (tag, arg)) in self.args.iter().zip(args.iter()).enumerate() {
            let offset = layout.offset(idx)?;
            match (tag, arg) {
                (JitTypeTag::Null, Val::Null) => write_i64(words, offset, 0),
                (JitTypeTag::Int, Val::Int(n)) => write_i64(words, offset, *n),
                (JitTypeTag::Bool, Val::Bool(b)) => {
                    write_i64(words, offset, if *b { 1 } else { 0 })
                }
                (JitTypeTag::Dec, Val::Dec(d)) => write_dec(words, offset, *d),
                (
                    JitTypeTag::Str
                    | JitTypeTag::Vec
                    | JitTypeTag::Map
                    | JitTypeTag::TypedMap(_)
                    | JitTypeTag::Boxed(_)
                    | JitTypeTag::Byte
                    | JitTypeTag::Bytes,
                    value,
                ) => write_i64(words, offset, new_owned_val(value.clone())),
                _ => return Err(format!("Unsupported JIT argument type: {:?}", tag)),
            }
        }

        Ok(())
    }
}

impl TypeSig {
    /// [`Self::encode_args`] for arguments the caller gives up: each owned
    /// value goes into its handle as it is.
    fn encode_args_owned(
        &self,
        args: Vec<Val>,
        layout: &AbiLayout,
        words: &mut [u64],
    ) -> Result<(), String> {
        debug_assert!(
            self.arity as usize == args.len()
                && self
                    .args
                    .iter()
                    .zip(args.iter())
                    .all(|(tag, val)| tag.matches_val(val)),
            "JIT type guard mismatch"
        );
        debug_assert_eq!(words.len(), layout.word_len());

        for (idx, (tag, arg)) in self.args.iter().zip(args).enumerate() {
            let offset = layout.offset(idx)?;
            match (tag, arg) {
                (JitTypeTag::Null, Val::Null) => write_i64(words, offset, 0),
                (JitTypeTag::Int, Val::Int(n)) => write_i64(words, offset, n),
                (JitTypeTag::Bool, Val::Bool(b)) => write_i64(words, offset, if b { 1 } else { 0 }),
                (JitTypeTag::Dec, Val::Dec(d)) => write_dec(words, offset, d),
                (
                    JitTypeTag::Str
                    | JitTypeTag::Vec
                    | JitTypeTag::Map
                    | JitTypeTag::TypedMap(_)
                    | JitTypeTag::Boxed(_)
                    | JitTypeTag::Byte
                    | JitTypeTag::Bytes,
                    value,
                ) => write_i64(words, offset, new_owned_val(value)),
                _ => return Err(format!("Unsupported JIT argument type: {:?}", tag)),
            }
        }

        Ok(())
    }
}

impl JitTypeTag {
    fn raw_kind(&self) -> Option<RawKind> {
        match self {
            JitTypeTag::Null => Some(RawKind::Null),
            JitTypeTag::Int => Some(RawKind::Int),
            JitTypeTag::Bool => Some(RawKind::Bool),
            JitTypeTag::Dec => Some(RawKind::Dec),
            JitTypeTag::Str
            | JitTypeTag::Vec
            | JitTypeTag::Map
            | JitTypeTag::TypedMap(_)
            | JitTypeTag::Boxed(_)
            | JitTypeTag::Byte
            | JitTypeTag::Bytes => Some(RawKind::OwnedVal),
        }
    }
}

impl AbiLayout {
    fn for_args(args: &[JitTypeTag]) -> Result<Self, String> {
        let kinds: Result<Vec<_>, _> = args
            .iter()
            .map(|tag| {
                tag.raw_kind()
                    .ok_or_else(|| format!("Unsupported JIT specialization type: {:?}", tag))
            })
            .collect();
        Self::for_raw_kinds(&kinds?)
    }

    fn for_raw_kinds(kinds: &[RawKind]) -> Result<Self, String> {
        let mut offsets = Vec::with_capacity(kinds.len());
        let mut size = 0usize;
        for kind in kinds {
            size = align_up(size, raw_kind_align(*kind));
            offsets.push(size);
            size += raw_kind_size(*kind);
        }
        Ok(Self {
            offsets,
            size: align_up(size, 8),
        })
    }

    fn for_result(kind: JitValueKind) -> Self {
        let raw_kind = kind.raw_kind();
        let size = align_up(raw_kind_size(raw_kind), 8);
        Self {
            offsets: vec![0],
            size,
        }
    }

    fn offset(&self, idx: usize) -> Result<usize, String> {
        self.offsets
            .get(idx)
            .copied()
            .ok_or_else(|| format!("Missing ABI slot {}", idx))
    }

    fn word_len(&self) -> usize {
        self.size.max(8) / 8
    }
}

impl JitValueKind {
    fn raw_kind(self) -> RawKind {
        match self {
            JitValueKind::Int => RawKind::Int,
            JitValueKind::Bool => RawKind::Bool,
            JitValueKind::Dec => RawKind::Dec,
            JitValueKind::Null => RawKind::Null,
            JitValueKind::OwnedVal => RawKind::OwnedVal,
        }
    }

    fn decode_result(self, words: &[u64]) -> Result<Val, String> {
        Ok(match self {
            JitValueKind::Int => Val::Int(read_i64(words, 0)),
            JitValueKind::Bool => Val::Bool(read_i64(words, 0) != 0),
            JitValueKind::Dec => Val::Dec(read_dec(words, 0)),
            JitValueKind::Null => Val::Null,
            JitValueKind::OwnedVal => unsafe { take_owned_val(read_i64(words, 0)) },
        })
    }
}

fn raw_kind_size(kind: RawKind) -> usize {
    match kind {
        RawKind::Int
        | RawKind::Bool
        | RawKind::Null
        | RawKind::OwnedVal
        | RawKind::TypeTag
        | RawKind::StringConst => mem::size_of::<i64>(),
        RawKind::Dec => mem::size_of::<D256>(),
    }
}

fn raw_kind_align(kind: RawKind) -> usize {
    match kind {
        RawKind::Int
        | RawKind::Bool
        | RawKind::Null
        | RawKind::OwnedVal
        | RawKind::TypeTag
        | RawKind::StringConst => mem::align_of::<i64>(),
        RawKind::Dec => mem::align_of::<D256>(),
    }
}

fn align_up(size: usize, align: usize) -> usize {
    debug_assert!(align.is_power_of_two());
    (size + align - 1) & !(align - 1)
}

fn write_i64(words: &mut [u64], offset: usize, value: i64) {
    unsafe {
        let ptr = words.as_mut_ptr().cast::<u8>().add(offset).cast::<i64>();
        *ptr = value;
    }
}

fn read_i64(words: &[u64], offset: usize) -> i64 {
    unsafe {
        let ptr = words.as_ptr().cast::<u8>().add(offset).cast::<i64>();
        *ptr
    }
}

fn write_dec(words: &mut [u64], offset: usize, value: D256) {
    unsafe {
        let ptr = words.as_mut_ptr().cast::<u8>().add(offset).cast::<D256>();
        *ptr = value;
    }
}

fn read_dec(words: &[u64], offset: usize) -> D256 {
    unsafe {
        let ptr = words.as_ptr().cast::<u8>().add(offset).cast::<D256>();
        *ptr
    }
}

fn compile_supported_function(
    program: &BytecodeProgram,
    function_id: FunctionId,
    function_info: &FunctionInfo,
    signature: &TypeSig,
    names: CallNames<'_>,
) -> Result<JitCompiledFunction, String> {
    COMPILE_UNBOUND_NAMES.with(|unbound| unbound.borrow_mut().clear());
    COMPILE_READ_TRACING.set(false);
    let scope = names.scope_of(program, function_id, function_info);
    if function_info.instructions.len() > MAX_JIT_FUNCTION_INSTRUCTIONS {
        return Err(format!(
            "{FUNCTION_SIZE_BAILOUT}: the JIT compiles functions of up to \
             {MAX_JIT_FUNCTION_INSTRUCTIONS} instructions; this one has {}",
            function_info.instructions.len()
        ));
    }
    if signature.arity != function_info.arity {
        return Err("JIT arity mismatch".to_string());
    }
    if function_info.is_variadic {
        // Variadic functions expect their last param (`...rest`) to be the packed
        // Vec of remaining args, but `try_call_compiled` passes raw unpacked args
        // to the JIT. Forcing `sig.args[last] = Vec` makes the type guard match
        // calls like `or(Null, [])` where the second raw arg happens to be a Vec,
        // but the JIT body then treats that arg as the rest vec directly (e.g.
        // `is-empty(rest)` returns true for `[]` even though the real rest is
        // `[[]]`), producing wrong results. Skip JIT for variadic functions
        // until we pack rest args before invocation.
        return Err(unsupported_jit_bailout(
            "variadic",
            "JIT does not yet compile variadic functions",
        ));
    }
    if function_info.lazy_params.iter().any(|&lp| lp) {
        return Err(unsupported_jit_bailout(
            "lazy_params",
            "JIT does not yet compile functions with lazy parameters (scope visibility gap)"
                .to_string(),
        ));
    }
    if function_has_unsupported_lazy_paths(program, function_info, scope) {
        return Err(unsupported_jit_bailout(
            "lazy_thunk_shape",
            "JIT does not yet compile this lazy thunk bytecode shape safely",
        ));
    }
    if function_calls_interpreter_only_hotlib(program, function_id, function_info, names) {
        return Err(unsupported_jit_bailout(
            "hotlib_policy",
            "JIT policy marks a hotlib dependency as interpreter-only",
        ));
    }
    if calls_read_caller_locals(program, function_id, function_info) {
        return Err(unsupported_jit_bailout(
            "caller_locals",
            "a function this calls reads its locals by name",
        ));
    }
    if declares_after_closure(program, &function_info.instructions) {
        return Err(unsupported_jit_bailout(
            "forward_declaration",
            "a closure this makes reaches a declaration made after it",
        ));
    }
    if let Some(name) = shadowed_native_call(program, function_info, scope) {
        // The emitter, its kind predictions and the Err-use analysis all
        // treat a bare call to an intrinsic's name as the native op, so a
        // body where the name reaches another function runs interpreted.
        return Err(format!(
            "JIT shadowed core call: '{name}' reaches another function than the native one here"
        ));
    }
    for tag in &signature.args {
        if tag.raw_kind().is_none() {
            return Err(unsupported_jit_bailout(
                "specialization_type",
                format!("Unsupported JIT specialization type: {:?}", tag),
            ));
        }
    }

    // Self-calls read their results as the predicted return kind. A raw
    // guess for a self-recursive body comes first, then the conservative
    // prediction, so a wrong guess costs a retry rather than the compile.
    let predictions = predict_return_kinds(
        &function_info.instructions,
        program,
        function_id,
        signature,
        &function_info.param_names,
        scope,
    );
    let compile = |prediction, share_exits| {
        // Building the code can panic on a body the emitter gets wrong. The
        // interpreter runs the function then, instead of the run ending.
        crate::lang::user_code::run_user_code("jit:compile", || {
            compile_with_prediction(
                program,
                function_id,
                function_info,
                signature,
                prediction,
                scope,
                share_exits,
            )
        })
        .unwrap_or_else(|panic| {
            // The run goes on, so this line is all there is to see of it.
            tracing::warn!(
                "[JIT] compiling '{}' panicked, so the interpreter runs it: {panic}",
                function_info.name
            );
            Err(format!("{PANIC_BAILOUT}: {panic}"))
        })
    };
    let mut failure = String::new();
    let mut share_exits = false;
    for prediction in predictions {
        let mut compiled = compile(prediction, share_exits);
        if matches!(&compiled, Err(error) if jit_bailout_reason(error) == SHARE_EXITS_BAILOUT) {
            share_exits = true;
            compiled = compile(prediction, share_exits);
        }
        match compiled {
            Ok(compiled) => return Ok(compiled),
            // What a register holds depends on the prediction, and so may
            // what the emitter makes of it.
            Err(error) => {
                let reason = jit_bailout_reason(&error);
                let may_depend = reason == KIND_BAILOUT
                    || !(reason.starts_with("unsupported.")
                        || matches!(
                            reason,
                            FUNCTION_SIZE_BAILOUT | FINALIZE_BAILOUT | PANIC_BAILOUT
                        ));
                failure = error;
                if !may_depend {
                    break;
                }
            }
        }
    }
    Err(failure)
}

/// Compile a body as `prediction` says.
fn compile_with_prediction(
    program: &BytecodeProgram,
    function_id: FunctionId,
    function_info: &FunctionInfo,
    signature: &TypeSig,
    prediction: ReturnPrediction,
    scope: CallScope<'_>,
    share_exits: bool,
) -> Result<JitCompiledFunction, String> {
    let mut flag_builder = settings::builder();
    flag_builder
        .set("use_colocated_libcalls", "false")
        .map_err(|e| e.to_string())?;
    flag_builder
        .set("enable_verifier", "false")
        .map_err(|e| e.to_string())?;
    // The optimizer pays for itself: it leaves less code to allocate registers
    // for. It may drop repeated loads, so generated code must not wait on
    // memory another thread writes; cancellation is polled through a helper
    // call, which is never dropped.
    flag_builder
        .set("opt_level", "speed")
        .map_err(|e| e.to_string())?;
    let isa_builder = cranelift_native::builder().map_err(|e| e.to_string())?;
    let isa = isa_builder
        .finish(settings::Flags::new(flag_builder))
        .map_err(|e| e.to_string())?;

    let mut builder = JITBuilder::with_isa(isa, cranelift_module::default_libcall_names());
    builder.symbol("hot_jit_copy_dec", hot_jit_copy_dec as *const u8);
    builder.symbol("hot_jit_add_numeric", hot_jit_add_numeric as *const u8);
    builder.symbol("hot_jit_sub_numeric", hot_jit_sub_numeric as *const u8);
    builder.symbol("hot_jit_mul_numeric", hot_jit_mul_numeric as *const u8);
    builder.symbol("hot_jit_div_numeric", hot_jit_div_numeric as *const u8);
    builder.symbol("hot_jit_mod_numeric", hot_jit_mod_numeric as *const u8);
    builder.symbol("hot_jit_ne_numeric", hot_jit_ne_numeric as *const u8);
    builder.symbol("hot_jit_eq_numeric", hot_jit_eq_numeric as *const u8);
    builder.symbol("hot_jit_eq_general", hot_jit_eq_general as *const u8);
    builder.symbol("hot_jit_eq_value", hot_jit_eq_value as *const u8);
    builder.symbol("hot_jit_gt_numeric", hot_jit_gt_numeric as *const u8);
    builder.symbol("hot_jit_gte_numeric", hot_jit_gte_numeric as *const u8);
    builder.symbol("hot_jit_lt_numeric", hot_jit_lt_numeric as *const u8);
    builder.symbol("hot_jit_lte_numeric", hot_jit_lte_numeric as *const u8);
    builder.symbol(
        "hot_jit_truthy_general",
        hot_jit_truthy_general as *const u8,
    );
    builder.symbol(
        "hot_jit_clone_owned_val",
        hot_jit_clone_owned_val as *const u8,
    );
    builder.symbol(
        "hot_jit_drop_owned_val",
        hot_jit_drop_owned_val as *const u8,
    );
    builder.symbol("hot_jit_poll_cancel", hot_jit_poll_cancel as *const u8);
    builder.symbol("hot_jit_call_vm", hot_jit_call_vm as *const u8);
    builder.symbol("hot_jit_call_vm_local", hot_jit_call_vm as *const u8);
    builder.symbol("hot_jit_tail_call_vm", hot_jit_tail_call_vm as *const u8);
    builder.symbol(
        "hot_jit_tail_call_vm_local",
        hot_jit_tail_call_vm as *const u8,
    );
    builder.symbol("hot_jit_call_halted", hot_jit_call_halted as *const u8);
    builder.symbol("hot_jit_binop_general", hot_jit_binop_general as *const u8);
    builder.symbol("hot_jit_cmp_general", hot_jit_cmp_general as *const u8);
    builder.symbol("hot_jit_order_general", hot_jit_order_general as *const u8);
    builder.symbol("hot_jit_is_err", hot_jit_is_err as *const u8);
    builder.symbol("hot_jit_failure_err", hot_jit_failure_err as *const u8);
    builder.symbol("hot_jit_consume_err", hot_jit_consume_err as *const u8);
    builder.symbol("hot_jit_owned_raw_arg", hot_jit_owned_raw_arg as *const u8);
    builder.symbol(
        "hot_jit_self_call_owned_arg",
        hot_jit_self_call_owned_arg as *const u8,
    );
    builder.symbol(
        "hot_jit_call_vm_by_name",
        hot_jit_call_vm_by_name as *const u8,
    );
    builder.symbol(
        "hot_jit_promote_to_owned",
        hot_jit_promote_to_owned as *const u8,
    );
    builder.symbol("hot_jit_make_vec", hot_jit_make_vec as *const u8);
    builder.symbol("hot_jit_make_map", hot_jit_make_map as *const u8);
    builder.symbol(
        "hot_jit_run_fused_pipeline",
        hot_jit_run_fused_pipeline as *const u8,
    );
    builder.symbol(
        "hot_jit_take_owned_int",
        hot_jit_take_owned_int as *const u8,
    );
    builder.symbol("hot_jit_call_lib", hot_jit_call_lib as *const u8);
    builder.symbol("hot_jit_call_lib_take", hot_jit_call_lib_take as *const u8);
    builder.symbol("hot_jit_dot_access", hot_jit_dot_access as *const u8);
    builder.symbol(
        "hot_jit_dot_access_or_default",
        hot_jit_dot_access_or_default as *const u8,
    );
    builder.symbol("hot_jit_merge_maps", hot_jit_merge_maps as *const u8);
    builder.symbol(
        "hot_jit_template_interpolate",
        hot_jit_template_interpolate as *const u8,
    );
    builder.symbol(
        "hot_jit_extract_inner_val",
        hot_jit_extract_inner_val as *const u8,
    );
    builder.symbol("hot_jit_ensure_result", hot_jit_ensure_result as *const u8);
    builder.symbol(
        "hot_jit_consume_subject",
        hot_jit_consume_subject as *const u8,
    );
    builder.symbol("hot_jit_set_element", hot_jit_set_element as *const u8);
    builder.symbol(
        "hot_jit_construct_typed",
        hot_jit_construct_typed as *const u8,
    );
    builder.symbol("hot_jit_lookup_var", hot_jit_lookup_var as *const u8);
    builder.symbol(
        "hot_jit_lookup_var_required",
        hot_jit_lookup_var_required as *const u8,
    );
    builder.symbol("hot_jit_vec_push", hot_jit_vec_push as *const u8);
    builder.symbol("hot_jit_get_type_path", hot_jit_get_type_path as *const u8);
    builder.symbol("hot_jit_is_type_check", hot_jit_is_type_check as *const u8);
    builder.symbol("hot_jit_str_ends_with", hot_jit_str_ends_with as *const u8);
    builder.symbol(
        "hot_jit_lookup_var_or_default",
        hot_jit_lookup_var_or_default as *const u8,
    );
    builder.symbol(
        "hot_jit_call_with_spread",
        hot_jit_call_with_spread as *const u8,
    );
    builder.symbol(
        "hot_jit_populate_closure",
        hot_jit_populate_closure as *const u8,
    );
    builder.symbol(
        "hot_jit_str_starts_with",
        hot_jit_str_starts_with as *const u8,
    );
    builder.symbol(
        "hot_jit_dynamic_dot_access",
        hot_jit_dynamic_dot_access as *const u8,
    );
    builder.symbol(
        "hot_jit_dynamic_dot_set",
        hot_jit_dynamic_dot_set as *const u8,
    );
    builder.symbol("hot_jit_dot_set", hot_jit_dot_set as *const u8);
    builder.symbol(
        "hot_jit_make_vec_with_spread",
        hot_jit_make_vec_with_spread as *const u8,
    );
    builder.symbol("hot_jit_store_global", hot_jit_store_global as *const u8);
    builder.symbol("hot_jit_set_namespace", hot_jit_set_namespace as *const u8);
    builder.symbol(
        "hot_jit_check_constraint",
        hot_jit_check_constraint as *const u8,
    );
    builder.symbol("hot_jit_check_param", hot_jit_check_param as *const u8);
    builder.symbol(
        "hot_jit_set_pending_proven",
        hot_jit_set_pending_proven as *const u8,
    );
    builder.symbol("hot_jit_call_native", hot_jit_call_native as *const u8);
    builder.symbol(
        "hot_jit_define_function",
        hot_jit_define_function as *const u8,
    );
    builder.symbol("hot_jit_load_scoped", hot_jit_load_scoped as *const u8);
    builder.symbol("hot_jit_capture_var", hot_jit_capture_var as *const u8);
    builder.symbol("hot_jit_length", hot_jit_length as *const u8);
    builder.symbol("hot_jit_length_value", hot_jit_length_value as *const u8);
    builder.symbol("hot_jit_vec_append", hot_jit_vec_append as *const u8);
    builder.symbol("hot_jit_is_null", hot_jit_is_null as *const u8);
    builder.symbol(
        "hot_jit_check_consumable",
        hot_jit_check_consumable as *const u8,
    );
    builder.symbol("hot_jit_flow_begin", hot_jit_flow_begin as *const u8);
    builder.symbol("hot_jit_flow_end", hot_jit_flow_end as *const u8);
    builder.symbol("hot_jit_flow_branch", hot_jit_flow_branch as *const u8);
    builder.symbol("hot_jit_flow_unwind", hot_jit_flow_unwind as *const u8);
    // Freed on every path out, a failed compile's included.
    let mut module = CodeModule::new(JITModule::new(builder));
    COMPILE_DEC_CONSTANTS.with(|constants| constants.borrow_mut().clear());
    COMPILE_FLOW_TRACES.with(|traces| traces.borrow_mut().clear());
    COMPILE_FUSED_PLANS.with(|plans| plans.borrow_mut().clear());
    COMPILE_BAKED_VALS.with(|vals| vals.borrow_mut().clear());

    let ptr_ty = module.target_config().pointer_type();
    let mut sig = module.make_signature();
    sig.params.push(AbiParam::new(ptr_ty));
    sig.params.push(AbiParam::new(ptr_ty));
    // The call's depth, counted as the interpreter counts its calls.
    sig.params.push(AbiParam::new(types::I64));
    // The thread's stack limit (see `CallFrame`).
    sig.params.push(AbiParam::new(types::I64));
    if scope.counts_calls() {
        // The VM's call counter (see `CallFrame`).
        sig.params.push(AbiParam::new(ptr_ty));
    }
    sig.returns.push(AbiParam::new(ptr_ty));

    let name = format!(
        "hot_jit_{}_{}",
        function_id,
        function_info.name.replace(':', "_")
    );
    let func_id = module
        .declare_function(&name, Linkage::Local, &sig)
        .map_err(|e| e.to_string())?;

    let mut ctx = module.make_context();
    ctx.func.signature = sig;
    ctx.func.name = UserFuncName::user(0, func_id.as_u32());
    let self_func_ref = module.declare_func_in_func(func_id, &mut ctx.func);
    let helper_refs = declare_jit_helpers(&mut module, &mut ctx.func, ptr_ty)?;

    let mut fb_ctx = FunctionBuilderContext::new();
    let result_kind = {
        let mut fbx = FunctionBuilder::new(&mut ctx.func, &mut fb_ctx);
        let result_kind = build_supported_body(
            &mut fbx,
            program,
            function_id,
            function_info,
            signature,
            ptr_ty,
            self_func_ref,
            helper_refs,
            prediction,
            scope,
            share_exits,
        )?;
        fbx.finalize(module.target_config());
        result_kind
    };
    let needs_vm_scope = needs_vm_scope(&ctx.func, &helper_refs, self_func_ref);

    tracing::trace!("[JIT-IR] {} ->\n{}", function_info.name, ctx.func.display());

    let emitted = ctx.func.dfg.num_insts();
    #[cfg(test)]
    EMITTED_IR_FOR_TEST.with(|count| count.set(emitted));
    if emitted > MAX_JIT_IR_INSTRUCTIONS {
        return Err(format!(
            "{FUNCTION_SIZE_BAILOUT}: the JIT compiles functions of up to \
             {MAX_JIT_IR_INSTRUCTIONS} IR instructions; this one has {emitted}"
        ));
    }
    module
        .define_function(func_id, &mut ctx)
        .map_err(|e| e.to_string())?;
    module.clear_context(&mut ctx);
    // Finalizing can panic inside cranelift-jit, whose instruction-cache
    // flush on Linux AArch64 expects the membarrier syscall, which a seccomp
    // profile can deny. Decline to compile instead; the interpreter runs the
    // call, and this VM compiles nothing more.
    match crate::lang::user_code::run_user_code("jit:finalize", || {
        #[cfg(test)]
        if FAIL_FINALIZE_FOR_TEST.with(Cell::get) {
            panic!("injected JIT finalize failure");
        }
        module.finalize_definitions().map_err(|e| e.to_string())
    }) {
        Ok(finalized) => finalized.map_err(|e| format!("{FINALIZE_BAILOUT}: {e}"))?,
        Err(panic) => return Err(format!("{FINALIZE_BAILOUT}: {panic}")),
    }

    let arg_layout = AbiLayout::for_args(&signature.args)?;
    let result_word_len = AbiLayout::for_result(result_kind).word_len();
    let dec_constants =
        COMPILE_DEC_CONSTANTS.with(|constants| mem::take(&mut *constants.borrow_mut()));
    let flow_traces = COMPILE_FLOW_TRACES.with(|traces| mem::take(&mut *traces.borrow_mut()));
    let fused_plans = COMPILE_FUSED_PLANS.with(|plans| mem::take(&mut *plans.borrow_mut()));
    let baked_vals = COMPILE_BAKED_VALS.with(|vals| mem::take(&mut *vals.borrow_mut()));
    // Copied, not taken: a compile can come through here more than once,
    // and the names found before the first attempt count for each.
    let unbound = COMPILE_UNBOUND_NAMES.with(|unbound| unbound.borrow().clone());
    let entry = module.get_finalized_function(func_id) as usize;
    Ok(JitCompiledFunction {
        signature: signature.clone(),
        result_kind,
        needs_vm_scope,
        _module: module,
        entry,
        share: ShareFacts {
            tracing: COMPILE_READ_TRACING.get().then_some(scope.names.tracing),
            fusing: scope.names.fusing,
            param_arrows: scope.names.param_arrows.into(),
            unbound: unbound
                .into_iter()
                .map(|(namespace, name)| (namespace.into(), name.into()))
                .collect(),
        },
        _dec_constants: dec_constants,
        traces_flows: !flow_traces.is_empty(),
        counts_calls: scope.counts_calls(),
        _flow_traces: flow_traces,
        _fused_plans: fused_plans,
        _baked_vals: baked_vals,
        arg_layout,
        result_word_len,
        taken_params: crate::lang::moves::taken_parameters(
            &function_info.instructions,
            &function_info.moves,
            &function_info.param_names,
            &program.constants,
        ),
    })
}

fn function_has_unsupported_lazy_paths(
    program: &BytecodeProgram,
    function_info: &FunctionInfo,
    scope: CallScope<'_>,
) -> bool {
    let mut lazy_root_by_reg: AHashMap<u32, u32> = AHashMap::new();
    let mut used_lazy_roots = std::collections::HashSet::new();

    for (ip, instruction) in function_info.instructions.iter().enumerate() {
        match instruction {
            Instruction::LoadConst { dest, constant } => {
                if matches!(
                    program.constants.get(*constant as usize),
                    Some(Constant::Val(Val::Box(b)))
                        if b.as_any()
                            .downcast_ref::<crate::lang::bytecode::LambdaInfo>()
                            .is_some_and(|lambda| lambda.is_lazy_param)
                ) {
                    lazy_root_by_reg.insert(*dest, *dest);
                }
            }
            Instruction::Move { dest, src } => {
                if let Some(root) = lazy_root_by_reg.get(src).copied() {
                    lazy_root_by_reg.insert(*dest, root);
                }
            }
            Instruction::CallUserFunction {
                function_id,
                args_start,
                args_count,
                ..
            } => {
                let Some(callee) = program.functions.get(*function_id as usize) else {
                    continue;
                };
                if !callee.lazy_params.iter().any(|&lazy| lazy) {
                    continue;
                }
                if !lazy_call_args_match_params(callee, *args_start, *args_count, &lazy_root_by_reg)
                {
                    return true;
                }
                for idx in 0..usize::from(*args_count) {
                    if callee.lazy_params.get(idx).copied().unwrap_or(false) {
                        let reg = *args_start + idx as u32;
                        if let Some(root) = lazy_root_by_reg.get(&reg).copied() {
                            used_lazy_roots.insert(root);
                        }
                    }
                }
            }
            Instruction::Call {
                function: fn_reg,
                args_start,
                args_count,
                ..
            } => {
                let Some(fn_name) =
                    resolve_const_function_name(&function_info.instructions, program, ip, *fn_reg)
                else {
                    continue;
                };
                let Some(callee_id) = scope.resolve(program, &fn_name, *args_count) else {
                    continue;
                };
                let Some(callee) = program.functions.get(callee_id) else {
                    continue;
                };
                if !callee.lazy_params.iter().any(|&lazy| lazy) {
                    continue;
                }
                if !lazy_call_args_match_params(callee, *args_start, *args_count, &lazy_root_by_reg)
                {
                    return true;
                }
                for idx in 0..usize::from(*args_count) {
                    if callee.lazy_params.get(idx).copied().unwrap_or(false) {
                        let reg = *args_start + idx as u32;
                        if let Some(root) = lazy_root_by_reg.get(&reg).copied() {
                            used_lazy_roots.insert(root);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    lazy_root_by_reg
        .values()
        .any(|root| !used_lazy_roots.contains(root))
}

fn lazy_call_args_match_params(
    callee: &FunctionInfo,
    args_start: u32,
    args_count: u8,
    lazy_root_by_reg: &AHashMap<u32, u32>,
) -> bool {
    let count = usize::from(args_count);
    if callee.lazy_params.len() < count {
        return false;
    }
    (0..count).all(|idx| {
        let reg = args_start + idx as u32;
        if callee.lazy_params[idx] {
            lazy_root_by_reg.contains_key(&reg)
        } else {
            !lazy_root_by_reg.contains_key(&reg)
        }
    })
}

/// Whether this function itself calls a hotlib function only the interpreter
/// may call. Calling a function that does, such as `println`, is no reason not
/// to compile: the call goes through the VM, which interprets that function,
/// as a call from a lambda or by reference always has.
fn function_calls_interpreter_only_hotlib(
    program: &BytecodeProgram,
    function_id: FunctionId,
    function_info: &FunctionInfo,
    names: CallNames<'_>,
) -> bool {
    let scope = names.scope_of(program, function_id, function_info);
    let instructions = &function_info.instructions;
    instructions
        .iter()
        .enumerate()
        .any(|(ip, instruction)| match instruction {
            Instruction::CallLibBuiltin { function, .. } => {
                resolve_const_function_name(instructions, program, ip, *function)
                    .is_some_and(|name| hotlib_jit_policy_bails_out(&name))
            }
            Instruction::Call {
                function,
                args_count,
                ..
            } => resolve_const_function_name(instructions, program, ip, *function).is_some_and(
                |name| {
                    hotlib_jit_policy_bails_out(&name)
                        && scope.resolve(program, &name, *args_count).is_none()
                },
            ),
            _ => false,
        })
}

fn hotlib_jit_policy_bails_out(name: &str) -> bool {
    matches!(
        crate::lang::hot::get_hotlib_map()
            .get(name)
            .map(crate::lang::hot::HotLibFn::jit_policy),
        Some(crate::lang::hot::libmap::HotLibJitPolicy::JitBailout)
    )
}

#[cfg(test)]
thread_local! {
    /// How many fused runs compiled code on this thread has produced.
    static FUSED_RUNS_FOR_TEST: Cell<u64> = const { Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn fused_runs_for_test() -> u64 {
    FUSED_RUNS_FOR_TEST.with(Cell::get)
}

thread_local! {
    /// Whether a contained helper's panic is waiting for the compiled code
    /// it interrupted to return (see [`contain_helper_panic`]).
    static HELPER_PANIC_PENDING: Cell<bool> = const { Cell::new(false) };
    static HELPER_PANIC: std::cell::RefCell<Option<Box<dyn std::any::Any + Send>>> =
        const { std::cell::RefCell::new(None) };
}

/// Run a helper's body, holding a panic it raises. A panic can't unwind
/// through compiled frames, so it would abort the process. The helper
/// returns `fallback` instead, a value its compiled caller handles safely (a
/// halt or an Err), and [`JitCompiledFunction::call`] resumes the panic once
/// that code has returned, so the panic fails the run as it does in the
/// interpreter. Until then every contained helper returns its fallback at
/// once, so no more of the program runs.
fn contain_helper_panic<R>(fallback: impl FnOnce() -> R, body: impl FnOnce() -> R) -> R {
    if HELPER_PANIC_PENDING.with(Cell::get) {
        return fallback();
    }
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(body)) {
        Ok(result) => result,
        Err(payload) => {
            HELPER_PANIC.with(|held| *held.borrow_mut() = Some(payload));
            HELPER_PANIC_PENDING.with(|pending| pending.set(true));
            fallback()
        }
    }
}

/// Resume the panic a contained helper raised while compiled code ran.
fn resume_helper_panic() {
    if HELPER_PANIC_PENDING.with(|pending| pending.replace(false))
        && let Some(payload) = HELPER_PANIC.with(|held| held.borrow_mut().take())
    {
        std::panic::resume_unwind(payload);
    }
}

/// The fallback of a contained helper whose result is an Err or a value.
fn helper_panic_err() -> i64 {
    new_owned_val(Val::err(Val::Str("panic in a JIT helper".into())))
}

/// Defines each helper that runs hotlib or VM code, where a latent panic
/// would come from, as its `_body` with a panic held (see
/// [`contain_helper_panic`]) and `fallback` returned for it: `HALT_SENTINEL`
/// where the compiled caller checks for a halt, an Err where it takes an Err
/// or a value, false for a bare Bool.
macro_rules! contained_helpers {
    ($($helper:ident = $body:ident($($arg:ident: $ty:ty),*) -> $fallback:expr;)*) => {
        $(
            unsafe extern "C" fn $helper($($arg: $ty),*) -> i64 {
                contain_helper_panic(|| $fallback, || unsafe { $body($($arg),*) })
            }
        )*
    };
}

contained_helpers! {
    // A panic reads as a de-opt: the stages' own helpers then return at once.
    hot_jit_run_fused_pipeline = hot_jit_run_fused_pipeline_body(
        plan: i64, args_ptr: *const i64, args_count: i64
    ) -> 0;
    // Arithmetic and comparison in hotlib.
    hot_jit_add_numeric = hot_jit_add_numeric_body(
        out: *mut D256, left_kind: i64, left_raw: i64, right_kind: i64, right_raw: i64
    ) -> helper_panic_err();
    hot_jit_sub_numeric = hot_jit_sub_numeric_body(
        out: *mut D256, left_kind: i64, left_raw: i64, right_kind: i64, right_raw: i64
    ) -> helper_panic_err();
    hot_jit_mul_numeric = hot_jit_mul_numeric_body(
        out: *mut D256, left_kind: i64, left_raw: i64, right_kind: i64, right_raw: i64
    ) -> helper_panic_err();
    hot_jit_div_numeric = hot_jit_div_numeric_body(
        out: *mut D256, left_kind: i64, left_raw: i64, right_kind: i64, right_raw: i64
    ) -> helper_panic_err();
    hot_jit_mod_numeric = hot_jit_mod_numeric_body(
        out: *mut D256, left_kind: i64, left_raw: i64, right_kind: i64, right_raw: i64
    ) -> helper_panic_err();
    hot_jit_ne_numeric = hot_jit_ne_numeric_body(
        left_kind: i64, left_raw: i64, right_kind: i64, right_raw: i64
    ) -> HALT_SENTINEL;
    hot_jit_eq_numeric = hot_jit_eq_numeric_body(
        left_kind: i64, left_raw: i64, right_kind: i64, right_raw: i64
    ) -> HALT_SENTINEL;
    hot_jit_gt_numeric = hot_jit_gt_numeric_body(
        left_kind: i64, left_raw: i64, right_kind: i64, right_raw: i64
    ) -> HALT_SENTINEL;
    hot_jit_gte_numeric = hot_jit_gte_numeric_body(
        left_kind: i64, left_raw: i64, right_kind: i64, right_raw: i64
    ) -> HALT_SENTINEL;
    hot_jit_lt_numeric = hot_jit_lt_numeric_body(
        left_kind: i64, left_raw: i64, right_kind: i64, right_raw: i64
    ) -> HALT_SENTINEL;
    hot_jit_lte_numeric = hot_jit_lte_numeric_body(
        left_kind: i64, left_raw: i64, right_kind: i64, right_raw: i64
    ) -> HALT_SENTINEL;
    hot_jit_binop_general = hot_jit_binop_general_body(
        op: i64, left_kind: i64, left_raw: i64, right_kind: i64, right_raw: i64
    ) -> HALT_SENTINEL;
    hot_jit_cmp_general = hot_jit_cmp_general_body(
        op: i64, left_kind: i64, left_raw: i64, right_kind: i64, right_raw: i64
    ) -> HALT_SENTINEL;
    hot_jit_order_general = hot_jit_order_general_body(
        op: i64, left_kind: i64, left_raw: i64, right_kind: i64, right_raw: i64
    ) -> HALT_SENTINEL;

    // Calls into the VM and hotlib.
    hot_jit_call_vm = hot_jit_call_vm_at_depth(
        function_id: i64, args_ptr: *const i64, args_count: i64, depth: i64
    ) -> HALT_SENTINEL;
    hot_jit_tail_call_vm = hot_jit_tail_call_vm_body(
        function_id: i64, args_ptr: *const i64, args_count: i64, depth: i64
    ) -> HALT_SENTINEL;
    hot_jit_call_vm_by_name = hot_jit_call_vm_by_name_at_depth(
        name_ptr: i64, args_ptr: *const i64, args_count: i64, depth: i64
    ) -> HALT_SENTINEL;
    hot_jit_call_lib = hot_jit_call_lib_body(
        fn_name_ptr: i64, args_ptr: i64
    ) -> HALT_SENTINEL;
    hot_jit_call_lib_take = hot_jit_call_lib_take_body(
        fn_name_ptr: i64, args_ptr: i64
    ) -> HALT_SENTINEL;
    hot_jit_call_native = hot_jit_call_native_body(
        function_id: i64, args_ptr: *const i64, args_count: i64
    ) -> HALT_SENTINEL;
    hot_jit_call_with_spread = hot_jit_call_with_spread_body(
        name_ptr: i64, args_ptr: *const i64, args_count: i64, spread_mask: i64
    ) -> HALT_SENTINEL;

    // Formatting, types and constraints the VM checks.
    hot_jit_template_interpolate = hot_jit_template_interpolate_body(
        parts_ptr: *const i64, parts_count: i64
    ) -> HALT_SENTINEL;
    hot_jit_make_map = hot_jit_make_map_body(
        args_ptr: *const i64, entries: i64
    ) -> HALT_SENTINEL;
    hot_jit_make_vec = hot_jit_make_vec_body(
        args_ptr: *const i64, args_count: i64
    ) -> helper_panic_err();
    hot_jit_promote_to_owned = hot_jit_promote_to_owned_body(
        kind: i64, raw: i64
    ) -> helper_panic_err();
    hot_jit_ensure_result = hot_jit_ensure_result_body(
        val_ptr: i64
    ) -> HALT_SENTINEL;
    hot_jit_consume_subject = hot_jit_consume_subject_body(
        val_ptr: i64
    ) -> HALT_SENTINEL;
    hot_jit_owned_raw_arg = hot_jit_owned_raw_arg_body(
        function_id: i64, index: i64, raw: i64, kind: i64, out: *mut u8
    ) -> HALT_SENTINEL;
    hot_jit_dot_set = hot_jit_dot_set_body(
        obj: i64, key_ptr: i64, val_ptr: i64, back: i64
    ) -> HALT_SENTINEL;
    hot_jit_dynamic_dot_access = hot_jit_dynamic_dot_access_body(
        obj_ptr: i64, key_ptr: i64, take: i64
    ) -> HALT_SENTINEL;
    hot_jit_dynamic_dot_set = hot_jit_dynamic_dot_set_body(
        obj: i64, key_ptr: i64, val_ptr: i64, back: i64
    ) -> HALT_SENTINEL;
    hot_jit_construct_typed = hot_jit_construct_typed_body(
        src_ptr: i64, type_info_ptr: i64
    ) -> HALT_SENTINEL;
    hot_jit_is_type_check = hot_jit_is_type_check_body(
        val_ptr: i64, type_path_ptr: i64
    ) -> HALT_SENTINEL;
    hot_jit_check_constraint = hot_jit_check_constraint_body(
        src_ptr: i64, spec_ptr: i64, test: i64
    ) -> HALT_SENTINEL;
    hot_jit_check_param = hot_jit_check_param_body(
        src_ptr: i64, spec_ptr: i64, mask: i64, each: i64
    ) -> HALT_SENTINEL;
}

/// What a traced inline flow's `call:start` event says of it, for
/// `hot_jit_flow_begin`: its type, the callable it was inlined from, and
/// where it is. The compiled function owns it (see `owned_flow_trace`).
struct FlowTrace {
    flow_type: FlowType,
    origin: Option<String>,
    source: Option<Box<crate::lang::bytecode::SourceLocation>>,
}

/// Compiled code of a traced call enters an inline flow, as the
/// interpreter's BeginFlow traces one (see `VirtualMachine::begin_compiled_flow`).
unsafe extern "C" fn hot_jit_flow_begin(trace_ptr: i64) {
    contain_helper_panic(
        || (),
        || {
            let vm_ptr = get_jit_vm_ptr();
            if vm_ptr.is_null() || trace_ptr == 0 {
                return;
            }
            let trace = unsafe { &*(trace_ptr as *const FlowTrace) };
            unsafe { &mut *vm_ptr }.begin_compiled_flow(
                trace.flow_type,
                trace.origin.as_deref(),
                trace.source.as_deref(),
            );
        },
    );
}

/// Compiled code ends the inline flow it entered, with the result in
/// `kind`/`raw` (a `HELPER_VAL_KIND_*` and its value). Borrows `raw`.
unsafe extern "C" fn hot_jit_flow_end(kind: i64, raw: i64) {
    contain_helper_panic(
        || (),
        || {
            let vm_ptr = get_jit_vm_ptr();
            if vm_ptr.is_null() {
                return;
            }
            let result = unsafe { decode_helper_val(kind, raw) };
            unsafe { &mut *vm_ptr }.end_compiled_flow(&result);
        },
    );
}

/// Compiled code enters the branch named by the `Str` at `name_ptr` of the
/// inline flow it is in, or leaves it (0).
unsafe extern "C" fn hot_jit_flow_branch(name_ptr: i64) {
    contain_helper_panic(
        || (),
        || {
            let vm_ptr = get_jit_vm_ptr();
            if vm_ptr.is_null() {
                return;
            }
            let branch = match name_ptr {
                0 => None,
                ptr => match unsafe { &*(ptr as *const Val) } {
                    Val::Str(name) => Some(name.to_arc()),
                    _ => None,
                },
            };
            unsafe { &mut *vm_ptr }.set_compiled_flow_branch(branch);
        },
    );
}

/// A self tail call jumps out of the `count` inline flows it is in: close
/// them untraced, as the interpreter's tail call does.
unsafe extern "C" fn hot_jit_flow_unwind(count: i64) {
    contain_helper_panic(
        || (),
        || {
            let vm_ptr = get_jit_vm_ptr();
            if vm_ptr.is_null() {
                return;
            }
            let vm = unsafe { &mut *vm_ptr };
            let depth = vm.flow_context_depth();
            vm.close_flows_from(depth.saturating_sub(usize::try_from(count).unwrap_or(0)));
        },
    );
}

/// Intrinsic helpers return this sentinel when a Result.Err operand
/// triggered the strict-argument halt (failure state already set); emitted
/// code branches to an error return instead of using it as a result. Safe
/// on every helper ABI: success is 0 or an aligned pointer, booleans are
/// 0/1 — never 2.
const HALT_SENTINEL: i64 = 2;

/// What consumes an Err `hot_jit_consume_err` halts on (see `Consumer`).
const CONSUMER_OP: i64 = 0;
const CONSUMER_CORE: i64 = 1;
const CONSUMER_FUNCTION: i64 = 2;
const CONSUMER_NAMED: i64 = 3;
const CONSUMER_MATCH: i64 = 4;

const NUMERIC_KIND_INT: i64 = 1;
const NUMERIC_KIND_DEC: i64 = 2;
const NUMERIC_KIND_OWNED: i64 = 3;
const TYPE_TOKEN_NULL: i64 = 10;
const TYPE_TOKEN_INT: i64 = 11;
const TYPE_TOKEN_BOOL: i64 = 12;
const TYPE_TOKEN_DEC: i64 = 13;
const HELPER_VAL_KIND_INT: i64 = 1;
const HELPER_VAL_KIND_BOOL: i64 = 2;
const HELPER_VAL_KIND_DEC: i64 = 3;
const HELPER_VAL_KIND_NULL: i64 = 4;
const HELPER_VAL_KIND_OWNED: i64 = 5;
/// A `TypeTag` or `StringConst` token, for `hot_jit_eq_value` only.
const HELPER_VAL_KIND_TYPE_TOKEN: i64 = 6;
/// An `OwnedVal` handle the helper takes over, for `hot_jit_make_vec` only:
/// the code gives up a register nothing reads again (see `MakeVec`, `MakeMap`).
const HELPER_VAL_KIND_OWNED_TAKE: i64 = 7;

unsafe extern "C" fn hot_jit_copy_dec(src: *const D256, dst: *mut D256) {
    unsafe { *dst = *src };
}

unsafe fn hot_jit_add_numeric_body(
    out: *mut D256,
    left_kind: i64,
    left_raw: i64,
    right_kind: i64,
    right_raw: i64,
) -> i64 {
    let args = match unsafe {
        decode_strict_operands("add", left_kind, left_raw, right_kind, right_raw)
    } {
        Ok(args) => args,
        Err(msg) => return new_owned_val(Val::err(Val::Str(msg.into()))),
    };
    let result = crate::lang::hot::math::add(&args);
    write_numeric_result(out, "add", &args, result)
}

unsafe fn hot_jit_sub_numeric_body(
    out: *mut D256,
    left_kind: i64,
    left_raw: i64,
    right_kind: i64,
    right_raw: i64,
) -> i64 {
    let args = match unsafe {
        decode_strict_operands("sub", left_kind, left_raw, right_kind, right_raw)
    } {
        Ok(args) => args,
        Err(msg) => return new_owned_val(Val::err(Val::Str(msg.into()))),
    };
    let result = crate::lang::hot::math::sub(&args);
    write_numeric_result(out, "sub", &args, result)
}

unsafe fn hot_jit_mul_numeric_body(
    out: *mut D256,
    left_kind: i64,
    left_raw: i64,
    right_kind: i64,
    right_raw: i64,
) -> i64 {
    let args = match unsafe {
        decode_strict_operands("mul", left_kind, left_raw, right_kind, right_raw)
    } {
        Ok(args) => args,
        Err(msg) => return new_owned_val(Val::err(Val::Str(msg.into()))),
    };
    let result = crate::lang::hot::math::mul(&args);
    write_numeric_result(out, "mul", &args, result)
}

unsafe fn hot_jit_div_numeric_body(
    out: *mut D256,
    left_kind: i64,
    left_raw: i64,
    right_kind: i64,
    right_raw: i64,
) -> i64 {
    let args = match unsafe {
        decode_strict_operands("div", left_kind, left_raw, right_kind, right_raw)
    } {
        Ok(args) => args,
        Err(msg) => return new_owned_val(Val::err(Val::Str(msg.into()))),
    };
    let result = crate::lang::hot::math::div(&args);
    write_numeric_result(out, "div", &args, result)
}

unsafe fn hot_jit_mod_numeric_body(
    out: *mut D256,
    left_kind: i64,
    left_raw: i64,
    right_kind: i64,
    right_raw: i64,
) -> i64 {
    let args = match unsafe {
        decode_strict_operands("mod", left_kind, left_raw, right_kind, right_raw)
    } {
        Ok(args) => args,
        Err(msg) => return new_owned_val(Val::err(Val::Str(msg.into()))),
    };
    let result = crate::lang::hot::math::modulo(&args);
    write_numeric_result(out, "mod", &args, result)
}

unsafe fn hot_jit_ne_numeric_body(
    left_kind: i64,
    left_raw: i64,
    right_kind: i64,
    right_raw: i64,
) -> i64 {
    eval_numeric_cmp(
        crate::lang::hot::cmp::ne,
        "ne",
        left_kind,
        left_raw,
        right_kind,
        right_raw,
    )
}

unsafe fn hot_jit_eq_numeric_body(
    left_kind: i64,
    left_raw: i64,
    right_kind: i64,
    right_raw: i64,
) -> i64 {
    eval_numeric_cmp(
        crate::lang::hot::cmp::eq,
        "eq",
        left_kind,
        left_raw,
        right_kind,
        right_raw,
    )
}

unsafe fn hot_jit_gt_numeric_body(
    left_kind: i64,
    left_raw: i64,
    right_kind: i64,
    right_raw: i64,
) -> i64 {
    eval_numeric_cmp(
        crate::lang::hot::cmp::gt,
        "gt",
        left_kind,
        left_raw,
        right_kind,
        right_raw,
    )
}

unsafe fn hot_jit_gte_numeric_body(
    left_kind: i64,
    left_raw: i64,
    right_kind: i64,
    right_raw: i64,
) -> i64 {
    eval_numeric_cmp(
        crate::lang::hot::cmp::gte,
        "gte",
        left_kind,
        left_raw,
        right_kind,
        right_raw,
    )
}

unsafe fn hot_jit_lt_numeric_body(
    left_kind: i64,
    left_raw: i64,
    right_kind: i64,
    right_raw: i64,
) -> i64 {
    eval_numeric_cmp(
        crate::lang::hot::cmp::lt,
        "lt",
        left_kind,
        left_raw,
        right_kind,
        right_raw,
    )
}

unsafe fn hot_jit_lte_numeric_body(
    left_kind: i64,
    left_raw: i64,
    right_kind: i64,
    right_raw: i64,
) -> i64 {
    eval_numeric_cmp(
        crate::lang::hot::cmp::lte,
        "lte",
        left_kind,
        left_raw,
        right_kind,
        right_raw,
    )
}

/// JIT helper: a match arm's comparison (`Instruction::Eq`), of the values
/// as they are, as the interpreter's `Eq` compares them. An Ok or an Err is
/// a value like any other here: never unwrapped, never consumed, so an Err
/// subject is unequal to a literal arm and goes on to a `_` or `Any` arm.
/// Returns 1 or 0.
unsafe extern "C" fn hot_jit_eq_value(
    left_kind: i64,
    left_raw: i64,
    right_kind: i64,
    right_raw: i64,
) -> i64 {
    let left = unsafe { eq_value_operand(left_kind, left_raw) };
    let right = unsafe { eq_value_operand(right_kind, right_raw) };
    i64::from(left == right)
}

/// An operand of `hot_jit_eq_value`: an owned value borrowed in place, a
/// type token as its type's name, or a decoded scalar.
unsafe fn eq_value_operand<'a>(kind: i64, raw: i64) -> std::borrow::Cow<'a, Val> {
    match kind {
        HELPER_VAL_KIND_OWNED if raw != 0 => {
            std::borrow::Cow::Borrowed(unsafe { &*(raw as *const Val) })
        }
        HELPER_VAL_KIND_OWNED => std::borrow::Cow::Owned(Val::Null),
        HELPER_VAL_KIND_TYPE_TOKEN => {
            std::borrow::Cow::Owned(type_token_name(raw).map_or(Val::Null, Val::from))
        }
        _ => std::borrow::Cow::Owned(unsafe { decode_helper_val(kind, raw) }),
    }
}

unsafe extern "C" fn hot_jit_eq_general(
    left_kind: i64,
    left_raw: i64,
    right_kind: i64,
    right_raw: i64,
) -> i64 {
    // Strict-argument law: Result operands unwrap (Ok) or halt (Err) as at
    // interpreter call boundaries. On halt the failure state is set and 0
    // is the only in-band value for the bare-bool ABI.
    let left =
        match strict_prepare_operand(unsafe { decode_helper_val(left_kind, left_raw) }, "eq", 0) {
            Ok(v) => v,
            Err(_) => return HALT_SENTINEL,
        };
    let right = match strict_prepare_operand(
        unsafe { decode_helper_val(right_kind, right_raw) },
        "eq",
        1,
    ) {
        Ok(v) => v,
        Err(_) => return HALT_SENTINEL,
    };
    if left == right { 1 } else { 0 }
}

unsafe extern "C" fn hot_jit_truthy_general(kind: i64, raw: i64) -> i64 {
    let val = unsafe { decode_helper_val(kind, raw) };
    if val.is_truthy() { 1 } else { 0 }
}

unsafe extern "C" fn hot_jit_clone_owned_val(raw: i64) -> i64 {
    if owned_trace_enabled() {
        eprintln!("CLONE {raw:#x} from {:#x}", owned_trace_caller());
    }
    if raw == 0 {
        return 0;
    }
    let ptr = raw as *const Val;
    unsafe { Arc::increment_strong_count(ptr) };
    raw
}

/// Build the Err value for a strict-argument halt raised inside a
/// bare-bool JIT helper: the failure state was already set by
/// `strict_prepare_operand`; this materializes it as an OwnedVal Err for
/// the frame's error return (the Ok-but-failed JIT-frame pattern).
unsafe extern "C" fn hot_jit_failure_err() -> i64 {
    let vm_ptr = get_jit_vm_ptr();
    if vm_ptr.is_null() {
        return new_owned_val(Val::err(Val::Str("halted".into())));
    }
    let vm = unsafe { &*vm_ptr };
    let msg = vm
        .get_failure()
        .map(|f| f.msg)
        .unwrap_or_else(|| "halted".to_string());
    new_owned_val(Val::err(Val::Str(msg.into())))
}

/// Check whether an OwnedVal (Arc<Val> pointer) is a Result.Err variant.
/// Returns 1 if error, 0 otherwise. Does not modify reference counts.
unsafe extern "C" fn hot_jit_is_err(raw: i64) -> i64 {
    if raw == 0 {
        return 0;
    }
    let val = unsafe { &*(raw as *const Val) };
    if val.is_err() { 1 } else { 0 }
}

/// Compiled code consumes an Err (a raw self-call's result, or a numeric op's
/// overflow or zero divisor): halt the run as the interpreter does when it
/// consumes one (`unwrap_result_if_ok`), and return the failure for the frame
/// to return. Takes ownership of `raw`.
///
/// `consumer`, `payload` and `index` say what consumes it, so the halt names
/// it as the interpreter's would (`emit_consume_err`): `CONSUMER_OP` for the
/// VM's own operator, `CONSUMER_CORE` with an OwnedVal `Val::Str` naming the
/// core function, or `CONSUMER_FUNCTION` with a function id.
unsafe extern "C" fn hot_jit_consume_err(raw: i64, consumer: i64, payload: i64, index: i64) -> i64 {
    let vm_ptr = get_jit_vm_ptr();
    if vm_ptr.is_null()
        || raw == 0
        || raw == HALT_SENTINEL
        || raw == JIT_STACK_EXHAUSTED
        || raw == JIT_RECURSION_LIMIT
    {
        return raw;
    }
    let vm = unsafe { &mut *vm_ptr };
    // The call halted already, for a reason of its own.
    if vm.has_failed() || vm.has_cancelled() {
        return raw;
    }
    let value = unsafe { &*(raw as *const Val) }.clone();
    if !value.is_err() {
        return raw;
    }
    let index = index as usize;
    match consumer {
        CONSUMER_CORE => {
            let name = match unsafe { &*(payload as *const Val) } {
                Val::Str(name) => name.to_string(),
                _ => String::new(),
            };
            vm.consume_err_for_core(&name, index, &value);
        }
        CONSUMER_FUNCTION => {
            vm.consume_err_for_function(payload as FunctionId, index, &value);
        }
        CONSUMER_NAMED => {
            let name = called_name(vm, payload as FunctionId);
            vm.consume_err_for_core(&name, index, &value);
        }
        CONSUMER_MATCH => {
            vm.consume_err_for_match(&value);
        }
        _ => {
            let _ = vm.unwrap_result_if_ok(&value);
        }
    }
    // The run now holds the failure. Return it from the frame as an Err, as
    // the halt blocks do (`emit_halt_return`).
    unsafe { hot_jit_drop_owned_val(raw) };
    unsafe { hot_jit_failure_err() }
}

/// A self tail call passes an owned value to parameter `index` of
/// `function_id` that the compiled loop holds raw (an Int, Bool, Dec or Null,
/// as `kind` names it with a `HELPER_VAL_KIND_*`): prepare it as the
/// interpreter's call would. Writes the raw value to `out` (an i64, or a D256
/// for a Dec) and returns 0, halts on an Err (`HALT_SENTINEL`) naming the
/// parameter, or returns 1 for a value of another type, which the call passes
/// through the VM. Borrows `raw`.
unsafe fn hot_jit_owned_raw_arg_body(
    function_id: i64,
    index: i64,
    raw: i64,
    kind: i64,
    out: *mut u8,
) -> i64 {
    let vm_ptr = get_jit_vm_ptr();
    if vm_ptr.is_null() || out.is_null() {
        return 1;
    }
    if raw == 0 {
        return if kind == HELPER_VAL_KIND_NULL { 0 } else { 1 };
    }
    let vm = unsafe { &mut *vm_ptr };
    let value = unsafe { &*(raw as *const Val) };
    if value.is_err() {
        // The run now holds the failure.
        vm.consume_err_for_function(function_id as FunctionId, index as usize, value);
        return HALT_SENTINEL;
    }
    match (kind, vm.unwrap_result_if_ok(value)) {
        // The run now holds the failure.
        (_, Err(_)) => HALT_SENTINEL,
        (HELPER_VAL_KIND_INT, Ok(Val::Int(n))) => {
            unsafe { out.cast::<i64>().write(n) };
            0
        }
        (HELPER_VAL_KIND_BOOL, Ok(Val::Bool(b))) => {
            unsafe { out.cast::<i64>().write(i64::from(b)) };
            0
        }
        (HELPER_VAL_KIND_DEC, Ok(Val::Dec(d))) => {
            unsafe { out.cast::<D256>().write(d) };
            0
        }
        (HELPER_VAL_KIND_NULL, Ok(Val::Null)) => 0,
        _ => 1,
    }
}

/// A self call passes an owned value to a parameter compiled code holds
/// owned: prepare it as the interpreter's call would (Ok unwraps, Err halts
/// with the parameter named, unless the parameter keeps its argument), and
/// apply the arrow that can reach it, without nesting a call. `arrows` is a
/// `param_arrows_code`. Returns an owned handle to the value the call passes,
/// or `HALT_SENTINEL` if preparing it halts. Borrows `raw`, except with
/// `PARAM_ARROWS_ONLY` set, for an argument this call prepared already: only
/// the arrow runs, and the handle is the call's (returned as it is, or
/// released for the converted value) unless it halts.
unsafe fn hot_jit_self_call_owned_arg_body(
    function_id: i64,
    index: i64,
    arrows: i64,
    raw: i64,
) -> i64 {
    let vm_ptr = get_jit_vm_ptr();
    if raw != 0 && !vm_ptr.is_null() {
        let value = unsafe { &*(raw as *const Val) };
        let arrow_only = arrows & PARAM_ARROWS_ONLY != 0;
        let arrows = match arrows & !PARAM_ARROWS_ONLY {
            1 => ParamArrows::FromTagged,
            2 => ParamArrows::FromAny,
            _ => ParamArrows::None,
        };
        let vm = unsafe { &mut *vm_ptr };
        if arrow_only {
            // The argument was prepared by this call already: the call takes
            // it, as it is or converted, unless the arrow halts.
            return match vm.self_call_arg_arrow(function_id as u32, index as usize, value, arrows) {
                Ok(Some(converted)) => {
                    unsafe { hot_jit_drop_owned_val(raw) };
                    new_owned_val(converted)
                }
                Ok(None) => raw,
                Err(err) => vm_runtime_error_to_halt(vm, err),
            };
        }
        match vm.prepare_self_call_arg(function_id as u32, index as usize, value, arrows) {
            Ok(Some(prepared)) => return new_owned_val(prepared),
            Ok(None) => {}
            Err(err) => return vm_runtime_error_to_halt(vm, err),
        }
    }
    if arrows & PARAM_ARROWS_ONLY != 0 {
        return raw;
    }
    unsafe { hot_jit_clone_owned_val(raw) }
}

/// `hot_jit_self_call_owned_arg_body`, contained (see `contained_helpers!`)
/// past its usual case: an argument with nothing to prepare is cloned
/// without the panic guard's cost, which a loop pays on every iteration.
unsafe extern "C" fn hot_jit_self_call_owned_arg(
    function_id: i64,
    index: i64,
    arrows: i64,
    raw: i64,
) -> i64 {
    let vm_ptr = get_jit_vm_ptr();
    if raw != 0
        && arrows == param_arrows_code(ParamArrows::None)
        && !vm_ptr.is_null()
        && !unsafe { &*vm_ptr }.self_call_arg_needs_preparing(unsafe { &*(raw as *const Val) })
    {
        return unsafe { hot_jit_clone_owned_val(raw) };
    }
    contain_helper_panic(
        || HALT_SENTINEL,
        || unsafe { hot_jit_self_call_owned_arg_body(function_id, index, arrows, raw) },
    )
}

/// A flag of the `arrows` argument of `hot_jit_self_call_owned_arg`: the
/// argument is prepared already, so only its arrow runs.
const PARAM_ARROWS_ONLY: i64 = 4;

/// The `arrows` argument of `hot_jit_self_call_owned_arg`.
fn param_arrows_code(arrows: ParamArrows) -> i64 {
    match arrows {
        ParamArrows::None => 0,
        ParamArrows::FromTagged => 1,
        ParamArrows::FromAny => 2,
    }
}

unsafe extern "C" fn hot_jit_drop_owned_val(raw: i64) {
    if owned_trace_enabled() {
        eprintln!("DROP {raw:#x} from {:#x}", owned_trace_caller());
    }
    if raw == 0 {
        return;
    }
    let ptr = raw as *const Val;
    unsafe { Arc::decrement_strong_count(ptr) };
}

const BINOP_ADD: i64 = 0;
const BINOP_SUB: i64 = 1;
const BINOP_MUL: i64 = 2;
const BINOP_DIV: i64 = 3;
const BINOP_MOD: i64 = 4;

/// JIT helper: type-preserving binary arithmetic for operands that include OwnedVal.
/// Returns an OwnedVal handle wrapping the exact result type (Int stays Int, etc.).
/// The core function a lowered `BINOP_*` op stands for.
fn binop_core_name(op: i64) -> &'static str {
    match op {
        BINOP_ADD => "add",
        BINOP_SUB => "sub",
        BINOP_MUL => "mul",
        BINOP_DIV => "div",
        _ => "mod",
    }
}

/// The op code of `ne` among the comparisons `cmp_core_name` names.
const CMP_OP_NE: i64 = 5;

/// The core function a lowered comparison op stands for.
fn cmp_core_name(op: i64) -> &'static str {
    match op {
        0 => "lt",
        1 => "gt",
        2 => "lte",
        3 => "gte",
        4 => "eq",
        _ => "ne",
    }
}

unsafe fn hot_jit_binop_general_body(
    op: i64,
    left_kind: i64,
    left_raw: i64,
    right_kind: i64,
    right_raw: i64,
) -> i64 {
    // Strict-argument law: Result operands unwrap (Ok) or halt (Err) as at
    // interpreter call boundaries; on halt the failure state is set and the
    // Err reports through the OwnedVal error channel.
    let left = match strict_prepare_operand(
        unsafe { decode_helper_val(left_kind, left_raw) },
        binop_core_name(op),
        0,
    ) {
        Ok(v) => v,
        Err(_) => return HALT_SENTINEL,
    };
    let right = match strict_prepare_operand(
        unsafe { decode_helper_val(right_kind, right_raw) },
        binop_core_name(op),
        1,
    ) {
        Ok(v) => v,
        Err(_) => return HALT_SENTINEL,
    };
    let args = [left, right];
    use crate::lang::hot::r#type::HotResult;
    let native: fn(&[Val]) -> HotResult<Val> = match op {
        BINOP_ADD => crate::lang::hot::math::add,
        BINOP_SUB => crate::lang::hot::math::sub,
        BINOP_MUL => crate::lang::hot::math::mul,
        BINOP_DIV => crate::lang::hot::math::div,
        BINOP_MOD => crate::lang::hot::math::modulo,
        _ => {
            return new_owned_val(Val::err(Val::Str(
                format!("unknown binop op {}", op).into(),
            )));
        }
    };
    match native(&args) {
        HotResult::Ok(val) => new_owned_val(val),
        HotResult::Err(err) => native_refusal_handle(native, binop_core_name(op), &args, err),
    }
}

/// The answer to a lowered core call whose native refused `args`. A
/// numeric newtype's value is what hot-std's `Int | Dec` parameter reads,
/// so the native takes the arguments with those values in place; anything
/// else is `core_native_refusal_handle`'s.
fn native_refusal_handle(
    native: fn(&[Val]) -> crate::lang::hot::r#type::HotResult<Val>,
    core: &str,
    args: &[Val],
    native_err: Val,
) -> i64 {
    if let Some(values) = numeric_newtype_values(args)
        && let crate::lang::hot::r#type::HotResult::Ok(answer) = native(&values)
    {
        return new_owned_val(answer);
    }
    core_native_refusal_handle(core, args, native_err)
}

/// `args` with each numeric newtype's value (an Int or a Dec) in its
/// place, when any of them is one.
fn numeric_newtype_values(args: &[Val]) -> Option<Vec<Val>> {
    let vm_ptr = get_jit_vm_ptr();
    if vm_ptr.is_null() {
        return None;
    }
    let vm = unsafe { &*vm_ptr };
    let numeric = |arg: &Val| {
        vm.newtype_value(arg)
            .filter(|value| matches!(value, Val::Int(_) | Val::Dec(_)))
            .cloned()
    };
    if !args.iter().any(|arg| numeric(arg).is_some()) {
        return None;
    }
    Some(
        args.iter()
            .map(|arg| numeric(arg).unwrap_or_else(|| arg.clone()))
            .collect(),
    )
}

/// The operands of a lowered comparison that may hold any value.
/// Strict-argument law: Result operands unwrap (Ok) or halt (Err) as at
/// interpreter call boundaries. `None` is that halt: the failure state is
/// set, and the enclosing frame's boundary observes it.
unsafe fn cmp_general_operands(
    op: i64,
    left_kind: i64,
    left_raw: i64,
    right_kind: i64,
    right_raw: i64,
) -> Option<[Val; 2]> {
    let left = strict_prepare_operand(
        unsafe { decode_helper_val(left_kind, left_raw) },
        cmp_core_name(op),
        0,
    )
    .ok()?;
    let right = strict_prepare_operand(
        unsafe { decode_helper_val(right_kind, right_raw) },
        cmp_core_name(op),
        1,
    )
    .ok()?;
    Some([left, right])
}

/// JIT helper: type-preserving equality for operands that include OwnedVal.
/// Returns 1 (true) or 0 (false): any two values have an answer.
unsafe fn hot_jit_cmp_general_body(
    op: i64,
    left_kind: i64,
    left_raw: i64,
    right_kind: i64,
    right_raw: i64,
) -> i64 {
    let Some(args) =
        (unsafe { cmp_general_operands(op, left_kind, left_raw, right_kind, right_raw) })
    else {
        return HALT_SENTINEL;
    };
    use crate::lang::hot::r#type::HotResult;
    let result = match op {
        4 => crate::lang::hot::cmp::eq(&args),
        5 => crate::lang::hot::cmp::ne(&args),
        _ => return 0,
    };
    match result {
        HotResult::Ok(Val::Bool(b)) => {
            if b {
                1
            } else {
                0
            }
        }
        HotResult::Ok(v) => {
            if v.is_truthy() {
                1
            } else {
                0
            }
        }
        HotResult::Err(_) => 0,
    }
}

/// JIT helper: `lt`, `gt`, `lte` or `gte` for operands that include OwnedVal.
/// Operands with no order give an Err, which a raw Bool can't hold, so this
/// gives an owned value, as `hot_jit_binop_general` does.
unsafe fn hot_jit_order_general_body(
    op: i64,
    left_kind: i64,
    left_raw: i64,
    right_kind: i64,
    right_raw: i64,
) -> i64 {
    let Some(args) =
        (unsafe { cmp_general_operands(op, left_kind, left_raw, right_kind, right_raw) })
    else {
        return HALT_SENTINEL;
    };
    use crate::lang::hot::r#type::HotResult;
    let native: fn(&[Val]) -> HotResult<Val> = match op {
        0 => crate::lang::hot::cmp::lt,
        1 => crate::lang::hot::cmp::gt,
        2 => crate::lang::hot::cmp::lte,
        3 => crate::lang::hot::cmp::gte,
        _ => {
            return new_owned_val(Val::err(Val::Str(
                format!("unknown comparison op {}", op).into(),
            )));
        }
    };
    match native(&args) {
        HotResult::Ok(val) => new_owned_val(val),
        HotResult::Err(err) => native_refusal_handle(native, cmp_core_name(op), &args, err),
    }
}

/// JIT helper: call back into the VM to execute a user function.
/// `function_id` - the bytecode function ID to call
/// `args_ptr` - pointer to array of (kind: i64, raw: i64) pairs
/// `args_count` - number of arguments
/// Returns an OwnedVal handle to the result.
///
/// `function_id` has [`CALLED_BY_NAME`] set for a call the interpreter makes by
/// name.
unsafe fn hot_jit_call_vm_body(function_id: i64, args_ptr: *const i64, args_count: i64) -> i64 {
    let by_name = function_id & CALLED_BY_NAME != 0;
    let function_id = function_id & !CALLED_BY_NAME;
    let vm_ptr = get_jit_vm_ptr();
    if vm_ptr.is_null() {
        return new_owned_val(Val::err(Val::Str("JIT call_vm: no VM available".into())));
    }
    let vm = unsafe { &mut *vm_ptr };
    let count = args_count as usize;

    let mut args = Vec::with_capacity(count);
    for i in 0..count {
        let kind = unsafe { *args_ptr.add(i * 2) };
        let raw = unsafe { *args_ptr.add(i * 2 + 1) };
        args.push(unsafe { decode_helper_val(kind, raw) });
    }

    let error_capture = vm.error_capture_active;
    let finish = |vm: &mut VirtualMachine, result: crate::lang::runtime::vm::VmResult<Val>| {
        vm.pending_proven = None;
        match result {
            Ok(result) => new_owned_val(result),
            Err(err) => vm_error_to_owned_val(err, error_capture),
        }
    };
    use crate::lang::runtime::vm::native_wrapper::DirectPath;
    let path = vm.direct_path(function_id as u32);
    if path == DirectPath::Core {
        // A core writer, by the path that hands it what the code gave up, or
        // any core function, by the interpreter's path for these arguments.
        args = match vm.owned_core_call_from_compiled(function_id as u32, args) {
            Ok(result) => return finish(vm, result),
            Err(args) => args,
        };
        if let Some(result) = vm.core_call_from_compiled(function_id as u32, &args) {
            return finish(vm, result);
        }
    }
    // A function that wraps a native, by the native.
    if path != DirectPath::None
        && let Some(result) = vm.call_wrapped_native_from_compiled(function_id as u32, &args)
    {
        return finish(vm, result);
    }
    // Same runtime overload dispatch and implicit coercion as the
    // interpreter's CallUserFunction, with the arguments prepared for the
    // overload called.
    let function_id = match vm.overload_for_args(function_id as u32, &args) {
        Ok(chosen) => chosen.unwrap_or(function_id as u32),
        Err(err) => {
            // No overload takes the call, so the proof set for it is spent.
            vm.pending_proven = None;
            return vm_error_to_owned_val(err, error_capture);
        }
    };
    if by_name && let Some(err) = named_call_halt(vm, function_id, &args) {
        vm.pending_proven = None;
        return vm_error_to_owned_val(err, error_capture);
    }
    let target = crate::lang::runtime::vm::CallTarget::Function(function_id);
    let prepared = vm
        .prepare_call_args(target, args)
        .and_then(|args| vm.coerce_call_args(function_id, args));
    let args = match prepared {
        Ok(args) => args,
        Err(err) => {
            // The callee never ran, so the proof set for it is spent.
            vm.pending_proven = None;
            return vm_error_to_owned_val(err, error_capture);
        }
    };
    // The arguments go to the callee as they are: those the code gave up
    // (`HELPER_VAL_KIND_OWNED_TAKE`) are then the callee's alone. They are
    // coerced already.
    match vm.execute_coerced_user_function_owned(function_id, args) {
        Ok(result) => new_owned_val(result),
        Err(err) => vm_error_to_owned_val(err, error_capture),
    }
}

/// A call of `function_id` as compiled code makes it: its answer, or `None`
/// when it halts the code.
#[cfg(test)]
pub(crate) fn call_as_compiled_code(
    vm: &mut VirtualMachine,
    function_id: FunctionId,
    by_name: bool,
    args: &[Val],
) -> Option<Val> {
    let words: Vec<i64> = args
        .iter()
        .flat_map(|arg| [HELPER_VAL_KIND_OWNED_TAKE, new_owned_val(arg.clone())])
        .collect();
    let target = i64::from(function_id) | if by_name { CALLED_BY_NAME } else { 0 };
    let _guard = enter_jit_vm_ptr(vm);
    let answer = unsafe { hot_jit_call_vm_body(target, words.as_ptr(), args.len() as i64) };
    (answer != HALT_SENTINEL).then(|| unsafe { take_owned_val(answer) })
}

/// Set in the function id of a VM callback for a call by name (see
/// [`hot_jit_call_vm_body`]).
const CALLED_BY_NAME: i64 = 1 << 32;

/// The full name of `function_id`, as a call by name finds it.
fn called_name(vm: &VirtualMachine, function_id: FunctionId) -> String {
    match vm.program.functions.get(function_id as usize) {
        Some(function) if function.name.starts_with("::") => function.name.clone(),
        Some(function) => format!("{}/{}", function.namespace, function.name),
        None => String::new(),
    }
}

/// The halt of a call by name on an Err argument, with the message the
/// interpreter's call gives: it names a hot-std function by its native, and
/// not by its parameters.
fn named_call_halt(
    vm: &mut VirtualMachine,
    function_id: FunctionId,
    args: &[Val],
) -> Option<VmError> {
    let index = args
        .iter()
        .enumerate()
        .position(|(index, arg)| arg.is_err() && !vm.program.keeps_param(function_id, index))?;
    let name = called_name(vm, function_id);
    Some(vm.consume_err_for_core(&name, index, &args[index]))
}

thread_local! {
    /// The self tail calls that left compiled code by the VM and haven't
    /// returned, with how many of them each function has open.
    static TAIL_EXITS: RefCell<Vec<(FunctionId, u32)>> = const { RefCell::new(Vec::new()) };
}

/// How many calls the compiled tail calls of one function may nest. A loop
/// leaves its compiled code when an argument no longer has the type the code
/// was compiled for, and usually settles on another compiled signature after
/// one such exit. One whose argument keeps changing type (`div(n, 2)` is an
/// Int, then a Dec) would nest a call per iteration and run into the recursion
/// limit, so past this many the interpreter runs the rest of the loop, in one
/// frame.
const MAX_NESTED_TAIL_EXITS: u32 = 4;

/// An open tail exit of `function_id` (see [`TAIL_EXITS`]).
struct TailExit {
    function_id: FunctionId,
}

impl TailExit {
    fn open(function_id: FunctionId) -> Self {
        TAIL_EXITS.with_borrow_mut(|exits| {
            match exits.iter_mut().find(|(id, _)| *id == function_id) {
                Some((_, open)) => *open += 1,
                None => exits.push((function_id, 1)),
            }
        });
        Self { function_id }
    }

    /// Whether the interpreter has to run the calls of `function_id` now.
    fn interprets(function_id: FunctionId) -> bool {
        TAIL_EXITS.with_borrow(|exits| {
            exits
                .iter()
                .any(|&(id, open)| id == function_id && open > MAX_NESTED_TAIL_EXITS)
        })
    }
}

impl Drop for TailExit {
    fn drop(&mut self) {
        TAIL_EXITS.with_borrow_mut(|exits| {
            if let Some(at) = exits.iter().position(|(id, _)| *id == self.function_id) {
                exits[at].1 -= 1;
                if exits[at].1 == 0 {
                    exits.swap_remove(at);
                }
            }
        });
    }
}

/// `hot_jit_call_vm` for a self tail call.
unsafe fn hot_jit_tail_call_vm_body(
    function_id: i64,
    args_ptr: *const i64,
    args_count: i64,
    depth: i64,
) -> i64 {
    let _exit = TailExit::open(function_id as FunctionId);
    unsafe { hot_jit_call_vm_at_depth(function_id, args_ptr, args_count, depth) }
}

/// The VM's call depth while compiled code `depth` calls deep calls it. The VM
/// counted that code as the one call it entered, and none of the calls to
/// itself it has made since, so what it calls would go past the recursion
/// limit by as many.
struct CallDepth {
    vm: *mut VirtualMachine,
    entered: usize,
    own_calls: usize,
}

impl CallDepth {
    /// # Safety
    /// The JIT's VM pointer is null or valid until the guard is dropped.
    unsafe fn at(depth: i64) -> Self {
        let vm = get_jit_vm_ptr();
        let mut entered = 0;
        let mut own_calls = 0;
        if !vm.is_null() {
            let vm = unsafe { &mut *vm };
            entered = vm.user_function_depth();
            // Its first call has the depth `jit_entry_call_depth` gave it.
            own_calls = usize::try_from(depth)
                .unwrap_or(0)
                .saturating_sub(entered.max(1));
            vm.inherit_parallel_depths(vm.parallel_depth(), entered + own_calls);
            vm.enter_native_calls(own_calls);
        }
        Self {
            vm,
            entered,
            own_calls,
        }
    }
}

impl Drop for CallDepth {
    fn drop(&mut self) {
        if !self.vm.is_null() {
            let vm = unsafe { &mut *self.vm };
            vm.inherit_parallel_depths(vm.parallel_depth(), self.entered);
            vm.leave_native_calls(self.own_calls);
        }
    }
}

unsafe fn hot_jit_call_vm_at_depth(
    function_id: i64,
    args_ptr: *const i64,
    args_count: i64,
    depth: i64,
) -> i64 {
    let _depth = unsafe { CallDepth::at(depth) };
    unsafe { hot_jit_call_vm_body(function_id, args_ptr, args_count) }
}

unsafe fn hot_jit_call_vm_by_name_at_depth(
    name_ptr: i64,
    args_ptr: *const i64,
    args_count: i64,
    depth: i64,
) -> i64 {
    let _depth = unsafe { CallDepth::at(depth) };
    unsafe { hot_jit_call_vm_by_name_body(name_ptr, args_ptr, args_count) }
}

/// Whether a self call that left `status`, which isn't 0, halted. It returned
/// an Err otherwise, which `status` owns: a result like any other.
unsafe extern "C" fn hot_jit_call_halted(status: i64) -> i64 {
    let vm_ptr = get_jit_vm_ptr();
    let halted = matches!(
        status,
        HALT_SENTINEL | JIT_STACK_EXHAUSTED | JIT_RECURSION_LIMIT
    ) || (!vm_ptr.is_null() && {
        let vm = unsafe { &*vm_ptr };
        vm.has_failed() || vm.has_cancelled()
    });
    i64::from(halted)
}

/// JIT helper: promote a typed value to an OwnedVal.
/// Takes (kind, raw) and returns an OwnedVal handle.
unsafe fn hot_jit_promote_to_owned_body(kind: i64, raw: i64) -> i64 {
    let val = unsafe { decode_helper_val(kind, raw) };
    new_owned_val(val)
}

/// JIT helper: construct a Vec from (kind, raw) pairs.
/// `args_ptr` - pointer to array of (kind: i64, raw: i64) pairs
/// `args_count` - number of elements
/// Returns an OwnedVal handle to a Val::Vec.
unsafe fn hot_jit_make_vec_body(args_ptr: *const i64, args_count: i64) -> i64 {
    let count = args_count as usize;
    let mut elements = Vec::with_capacity(count);
    for i in 0..count {
        let kind = unsafe { *args_ptr.add(i * 2) };
        let raw = unsafe { *args_ptr.add(i * 2 + 1) };
        elements.push(unsafe { decode_helper_val(kind, raw) });
    }
    new_owned_val(Val::vec(elements))
}

/// JIT helper: build a map literal from `entries` (key, value) pairs encoded
/// at `args_ptr` as for [`hot_jit_make_vec`], two per entry, at its full
/// size. A key that fails shape validation halts the VM as the interpreter's
/// `MakeMap` does, draining any remaining taken handles first so none leak.
unsafe fn hot_jit_make_map_body(args_ptr: *const i64, entries: i64) -> i64 {
    let count = entries as usize;
    let mut map = crate::val::ValIndexMap::with_capacity_and_hasher(count, Default::default());
    for i in 0..count {
        let read = |slot: usize| unsafe {
            decode_helper_val(*args_ptr.add(slot * 2), *args_ptr.add(slot * 2 + 1))
        };
        let key = read(i * 2);
        let value = read(i * 2 + 1);
        if let Err(error) = key.check_shape("map key") {
            // Drain any remaining taken handles so the caller clearing its
            // taken registers does not leak their Arc<Val>s.
            for rest in (i + 1)..count {
                let _ = read(rest * 2);
                let _ = read(rest * 2 + 1);
            }
            let vm_ptr = get_jit_vm_ptr();
            if !vm_ptr.is_null() {
                let vm = unsafe { &mut *vm_ptr };
                return vm_runtime_error_to_halt(vm, VmError::runtime(error));
            }
            return new_owned_val(Val::err(Val::from(error)));
        }
        map.insert(key, value);
    }
    new_owned_val(Val::map(map))
}

/// JIT helper: run the fused pipeline `plan` over its source, encoded at
/// `args_ptr` as for [`hot_jit_make_vec`]: the arguments of its `range` call, or
/// its source collection. Returns an OwnedVal handle to the result, or 0 for a
/// de-opt, when the compiled code runs the pipeline's stages instead. The run
/// is pure and writes nothing, so a de-opt loses nothing.
unsafe fn hot_jit_run_fused_pipeline_body(plan: i64, args_ptr: *const i64, args_count: i64) -> i64 {
    let plan = unsafe { &*(plan as *const PipelinePlan) };
    let args: Vec<Val> = (0..args_count as usize)
        .map(|i| {
            let kind = unsafe { *args_ptr.add(i * 2) };
            let raw = unsafe { *args_ptr.add(i * 2 + 1) };
            unsafe { decode_helper_val(kind, raw) }
        })
        .collect();
    let run = if plan.range_source.is_some() {
        jit_hof::run_pipeline_range(plan, &args)
    } else {
        jit_hof::run_pipeline(plan, &args[0])
    };
    match run {
        FusedRun::Produced(result) => {
            jit_hof::record_fused_run();
            #[cfg(test)]
            FUSED_RUNS_FOR_TEST.with(|runs| runs.set(runs.get() + 1));
            new_owned_val(result)
        }
        FusedRun::Deopt => {
            jit_hof::record_fused_deopt();
            0
        }
    }
}

/// JIT helper: the `Int` in the OwnedVal handle `raw`, which it releases. A fused
/// `length` hands its count back this way to a register that holds it raw.
unsafe extern "C" fn hot_jit_take_owned_int(raw: i64) -> i64 {
    if raw == 0 {
        return 0;
    }
    let value = unsafe { Arc::from_raw(raw as *const Val) };
    match *value {
        Val::Int(n) => n,
        _ => 0,
    }
}

/// JIT helper: call a hotlib (Rust-native) function by name with a Vec of args.
/// `fn_name_ptr` - OwnedVal pointer to a Val::Str (the function name)
/// `args_ptr` - OwnedVal pointer to a Val::Vec (the arguments)
/// Returns an OwnedVal handle to the result.
unsafe fn hot_jit_call_lib_body(fn_name_ptr: i64, args_ptr: i64) -> i64 {
    let vm_ptr = get_jit_vm_ptr();
    if vm_ptr.is_null() {
        return new_owned_val(Val::err(Val::Str("JIT call_lib: no VM available".into())));
    }
    let vm = unsafe { &mut *vm_ptr };

    let fn_val = unsafe { &*(fn_name_ptr as *const Val) };
    let args_val = unsafe { &*(args_ptr as *const Val) };

    tracing::trace!("[JIT] call_lib: fn={:?}, args={:?}", fn_val, args_val);

    // Match the interpreter's CallLibBuiltin routing: when the function or the
    // whole argument Vec is a LambdaInfo (lazy thunk), route through
    // execute_call_lib_builtin, which evaluates it. A function among the
    // arguments is a value like the others.
    let is_thunk = |v: &Val| matches!(v, Val::Box(b) if b.as_any().downcast_ref::<crate::lang::bytecode::LambdaInfo>().is_some());

    let error_capture = vm.error_capture_active;

    if is_thunk(fn_val) || is_thunk(args_val) {
        match vm.execute_call_lib_builtin(&[fn_val.clone(), args_val.clone()]) {
            Ok(result) => {
                tracing::trace!("[JIT] call_lib_builtin result: {:?}", result);
                new_owned_val(result)
            }
            Err(err) => {
                tracing::trace!("[JIT] call_lib_builtin error: {}", err);
                vm_error_to_owned_val(err, error_capture)
            }
        }
    } else {
        let function_name = vm.value_to_string(fn_val);
        let args_owned: Vec<Val> = match args_val {
            Val::Vec(vec) => vec.to_vec(),
            other => vec![other.clone()],
        };
        // Strict-argument law: same preparation as the interpreter's
        // CallLibBuiltin handler (Ok auto-unwraps, Err halts).
        let args_prepared = match vm.prepare_lib_call_args(&function_name, args_owned) {
            Ok(args) => args,
            Err(err) => {
                tracing::trace!("[JIT] call_lib arg preparation halted: {}", err);
                return vm_error_to_owned_val(err, error_capture);
            }
        };

        match vm.execute_call_lib(&function_name, &args_prepared) {
            Ok(result) => {
                tracing::trace!("[JIT] call_lib result: {:?}", result);
                new_owned_val(result)
            }
            Err(err) => {
                tracing::trace!("[JIT] call_lib error: {}", err);
                vm_error_to_owned_val(err, error_capture)
            }
        }
    }
}

/// JIT helper: [`hot_jit_call_lib_body`] for an argument Vec the code gives
/// up, its register being dead after the call. The helper takes over the
/// handle `args_ptr`, as the interpreter's `CallLibBuiltin` takes a dead
/// argument register: an owning writer (`assoc`, `put`, ...) is then the
/// only holder of the collection it writes, and writes it in place.
unsafe fn hot_jit_call_lib_take_body(fn_name_ptr: i64, args_ptr: i64) -> i64 {
    let args_val = unsafe { take_owned_val(args_ptr) };
    let vm_ptr = get_jit_vm_ptr();
    if vm_ptr.is_null() {
        return new_owned_val(Val::err(Val::Str("JIT call_lib: no VM available".into())));
    }
    let vm = unsafe { &mut *vm_ptr };
    let fn_val = unsafe { &*(fn_name_ptr as *const Val) };
    let error_capture = vm.error_capture_active;

    // The same routing as `hot_jit_call_lib_body`: a function or an argument
    // Vec still to be evaluated goes through `execute_call_lib_builtin`.
    let is_thunk = |v: &Val| matches!(v, Val::Box(b) if b.as_any().downcast_ref::<crate::lang::bytecode::LambdaInfo>().is_some());
    if is_thunk(fn_val) || is_thunk(&args_val) {
        return match vm.execute_call_lib_builtin(&[fn_val.clone(), args_val]) {
            Ok(result) => new_owned_val(result),
            Err(err) => vm_error_to_owned_val(err, error_capture),
        };
    }

    let function_name = vm.value_to_string(fn_val);
    let args_owned: Vec<Val> = match args_val {
        Val::Vec(vec) => Arc::unwrap_or_clone(vec).into_inner(),
        other => vec![other],
    };
    let args_prepared = match vm.prepare_lib_call_args(&function_name, args_owned) {
        Ok(args) => args,
        Err(err) => return vm_error_to_owned_val(err, error_capture),
    };
    match vm.execute_call_lib_owned(&function_name, args_prepared) {
        Ok(result) => new_owned_val(result),
        Err(err) => vm_error_to_owned_val(err, error_capture),
    }
}

/// JIT helper: access a property on a value (dot access).
/// `obj_ptr` - OwnedVal pointer to the object
/// `prop_ptr` - pointer to a constant Val::Str or Val::Int, the property
/// Returns an OwnedVal handle to the property value.
///
/// `take` is nonzero when the code owns the object and writes the part back
/// next (see [`take_part_of_handle`]).
unsafe extern "C" fn hot_jit_dot_access(obj_ptr: i64, prop_ptr: i64, take: i64) -> i64 {
    if let Some(part) = unsafe { take_part_of_handle(obj_ptr, prop_ptr, take) } {
        return part;
    }
    let vm_ptr = get_jit_vm_ptr();
    if vm_ptr.is_null() {
        return new_owned_val(Val::err(Val::Str("JIT dot_access: no VM available".into())));
    }
    let vm = unsafe { &mut *vm_ptr };
    let obj_val = unsafe { &*(obj_ptr as *const Val) };
    let prop_val = unsafe { &*(prop_ptr as *const Val) };
    match vm.access_constant_property(obj_val, prop_val) {
        Ok(result) => new_owned_val(result),
        Err(err) => vm_runtime_error_to_halt(vm, err),
    }
}

/// JIT helper for deep-path access. It shares the VM's property semantics and
/// substitutes the supplied default only for a missing/Null value; semantic
/// errors still halt the compiled frame.
unsafe extern "C" fn hot_jit_dot_access_or_default(
    obj_ptr: i64,
    prop_ptr: i64,
    default_ptr: i64,
    take: i64,
) -> i64 {
    if let Some(part) = unsafe { take_part_of_handle(obj_ptr, prop_ptr, take) } {
        return part;
    }
    let vm_ptr = get_jit_vm_ptr();
    if vm_ptr.is_null() {
        return HALT_SENTINEL;
    }
    let vm = unsafe { &mut *vm_ptr };
    let obj_val = unsafe { &*(obj_ptr as *const Val) };
    let prop_val = unsafe { &*(prop_ptr as *const Val) };
    let default_val = unsafe { &*(default_ptr as *const Val) };
    match vm.access_constant_property(obj_val, prop_val) {
        Ok(Val::Null) => new_owned_val(default_val.clone()),
        Ok(result) => new_owned_val(result),
        Err(error) => vm_runtime_error_to_halt(vm, error),
    }
}

/// JIT helper: merge source map into target map, as the VM's `MergeMaps`
/// does: a constructed source contributes its fields.
/// `target` is a handle this takes, so a map nothing else holds is written in
/// place. An empty target becomes the source's own storage.
/// Returns an OwnedVal handle to the merged map, or `HALT_SENTINEL` with the
/// interpreter's halt when either isn't a map.
unsafe extern "C" fn hot_jit_merge_maps(target: i64, source_ptr: i64) -> i64 {
    let target = unsafe { take_owned_val(target) };
    let source = unsafe { &*(source_ptr as *const Val) }.clone();
    match crate::lang::runtime::vm::merge_map_spread_owned(target, source) {
        Ok(merged) => new_owned_val(merged),
        Err(err) => vm_error_to_halt(err),
    }
}

/// JIT helper: template string interpolation.
/// `parts_ptr` - pointer to array of (kind: i64, raw: i64) pairs
/// `parts_count` - number of parts
/// Returns an OwnedVal handle to the concatenated Val::Str, or
/// `HALT_SENTINEL` when a part is an Err: it shares the interpreter's
/// interpolation, which consumes each part's Result.
unsafe fn hot_jit_template_interpolate_body(parts_ptr: *const i64, parts_count: i64) -> i64 {
    let vm_ptr = get_jit_vm_ptr();
    let count = parts_count as usize;
    let parts: Vec<Val> = (0..count)
        .map(|i| unsafe { decode_helper_val(*parts_ptr.add(i * 2), *parts_ptr.add(i * 2 + 1)) })
        .collect();
    if vm_ptr.is_null() {
        let mut result = String::new();
        for val in parts.iter().filter(|val| !matches!(val, Val::Null)) {
            result.push_str(&val.to_string());
        }
        return new_owned_val(Val::Str(result.into()));
    }
    let vm = unsafe { &mut *vm_ptr };
    match vm.interpolate_template(parts) {
        Ok(value) => new_owned_val(value),
        Err(error) => vm_runtime_error_to_halt(vm, error),
    }
}

/// JIT helper: extract $val from a typed map (for match arms on typed values).
/// If the value is a Map with $type and $val, returns the $val.
/// Otherwise returns the value unchanged.
unsafe extern "C" fn hot_jit_extract_inner_val(src_ptr: i64) -> i64 {
    let src_val = unsafe { &*(src_ptr as *const Val) };
    let extracted = match src_val {
        Val::Map(map) if crate::val::tagged_type_name(map).is_some() => map
            .get(&Val::from("$val"))
            .cloned()
            .unwrap_or_else(|| src_val.clone()),
        _ => src_val.clone(),
    };
    new_owned_val(extracted)
}

/// JIT helper: wrap a value in Result.Ok if it isn't already a Result.
/// If the value is a lazy thunk, evaluates it first with result-checking suppressed.
unsafe fn hot_jit_ensure_result_body(val_ptr: i64) -> i64 {
    if val_ptr == 0 {
        return new_owned_val(Val::Null);
    }
    let val = unsafe { &*(val_ptr as *const Val) };

    // A lazy value is forced as the interpreter forces it; a halt while
    // computing it halts the compiled frame too.
    let vm_ptr = get_jit_vm_ptr();
    let val = if vm_ptr.is_null() {
        val.clone()
    } else {
        let vm = unsafe { &mut *vm_ptr };
        match vm.force_lazy(val) {
            Ok(value) => value,
            Err(err) => return vm_runtime_error_to_halt(vm, err),
        }
    };

    // Check if already a Result type
    if let Val::Map(ref map) = val
        && let Some(s) = crate::val::tagged_type_name(map)
        && (s == "::hot::type/Result.Ok" || s == "::hot::type/Result.Err")
        && crate::val::is_tagged_wrapper(map)
    {
        return new_owned_val(val);
    }

    // Wrap in Result.Ok
    let mut map = ValIndexMap::default();
    map.insert(Val::from("$type"), Val::from("::hot::type/Result.Ok"));
    map.insert(Val::from("$val"), val);
    new_owned_val(Val::map(map))
}

/// JIT helper: the subject of a `match` with no arm that names `Result`
/// (`VirtualMachine::consume_match_subject`).
unsafe fn hot_jit_consume_subject_body(val_ptr: i64) -> i64 {
    if val_ptr == 0 {
        return new_owned_val(Val::Null);
    }
    let value = unsafe { &*(val_ptr as *const Val) }.clone();
    let vm_ptr = get_jit_vm_ptr();
    if vm_ptr.is_null() {
        return new_owned_val(value);
    }
    let vm = unsafe { &mut *vm_ptr };
    match vm.consume_match_subject(value) {
        Ok(subject) => new_owned_val(subject),
        Err(err) => vm_runtime_error_to_halt(vm, err),
    }
}

/// JIT helper: set an element in a collection (map or vec).
/// `collection` - OwnedVal handle to a Val::Map or Val::Vec, which this takes:
/// a collection nothing else holds is written in place
/// `index_ptr` - OwnedVal pointer to the key/index
/// `value_ptr` - OwnedVal pointer to the value to set
/// Returns an OwnedVal handle to the updated collection.
unsafe extern "C" fn hot_jit_set_element(collection: i64, index_ptr: i64, value_ptr: i64) -> i64 {
    let collection_val = unsafe { take_owned_val(collection) };
    let index_val = unsafe { &*(index_ptr as *const Val) };
    let value_val = unsafe { &*(value_ptr as *const Val) };
    if let Err(error) = index_val.check_shape("map key") {
        return new_owned_val(Val::err(Val::from(error)));
    }
    match collection_val {
        Val::Map(mut map) => {
            crate::val::make_mut(&mut map).insert(index_val.clone(), value_val.clone());
            new_owned_val(Val::Map(map))
        }
        Val::Vec(mut vec) => {
            if let Val::Int(idx) = index_val {
                let idx = *idx;
                if idx >= 0 && (idx as usize) < vec.len() {
                    crate::val::make_mut(&mut vec)[idx as usize] = value_val.clone();
                    new_owned_val(Val::Vec(vec))
                } else {
                    new_owned_val(Val::err(Val::Str(
                        format!("Vector index {} out of bounds (length: {})", idx, vec.len())
                            .into(),
                    )))
                }
            } else {
                new_owned_val(Val::err(Val::Str(
                    format!("Vector index must be an integer, got: {:?}", index_val).into(),
                )))
            }
        }
        _ => new_owned_val(Val::err(Val::Str(
            format!(
                "SetElement can only be used on maps or vectors, got: {:?}",
                collection_val
            )
            .into(),
        ))),
    }
}

/// JIT helper: construct a typed value.
/// `src_ptr` - OwnedVal pointer to the source data
/// `type_info_ptr` - OwnedVal pointer to the type info constant (a Map with $type, $fields, etc.)
/// Returns an OwnedVal handle to the typed value.
unsafe fn hot_jit_construct_typed_body(src_ptr: i64, type_info_ptr: i64) -> i64 {
    let vm_ptr = get_jit_vm_ptr();
    if vm_ptr.is_null() {
        return new_owned_val(Val::err(Val::Str(
            "JIT construct_typed: no VM available".into(),
        )));
    }
    let vm = unsafe { &mut *vm_ptr };
    let src_val = unsafe { &*(src_ptr as *const Val) };
    let type_info_val = unsafe { &*(type_info_ptr as *const Val) };
    match vm.construct_typed_recursive(src_val, type_info_val) {
        Ok(result) => new_owned_val(result),
        // A constructor that halted (a missing function, say) halts here
        // too, as the interpreter's does, under an error capture as well:
        // an Err value is a constructor's result, never its failure.
        Err(err) => vm_runtime_error_to_halt(vm, err),
    }
}

/// JIT helper: a `CheckConstraint`, through the VM's checked path. Returns
/// an OwnedVal handle to the checked value, the `ConstraintError` Err, or a
/// `test` check's Bool; HALT_SENTINEL when the check halted.
unsafe fn hot_jit_check_constraint_body(src_ptr: i64, spec_ptr: i64, test: i64) -> i64 {
    let vm_ptr = get_jit_vm_ptr();
    if vm_ptr.is_null() {
        return new_owned_val(Val::err(Val::Str(
            "JIT check_constraint: no VM available".into(),
        )));
    }
    let vm = unsafe { &mut *vm_ptr };
    let value = unsafe { &*(src_ptr as *const Val) }.clone();
    let spec = unsafe { &*(spec_ptr as *const Val) };
    // A halt halts under an error capture too: the interpreter captures
    // only a call's failure.
    match vm.execute_check_constraint(value, spec, test != 0) {
        Ok(result) => new_owned_val(result),
        Err(err) => vm_runtime_error_to_halt(vm, err),
    }
}

/// JIT helper: a `CheckParam` on an owned value. Returns 0 when the value
/// stays as it is, reading it in place; otherwise an OwnedVal handle to the
/// converted value or the `ConstraintError` Err. Primitive checks never look up
/// a name or run Hot code (see `JitHelperRefs::scope_free`).
unsafe fn hot_jit_check_param_body(src_ptr: i64, spec_ptr: i64, mask: i64, each: i64) -> i64 {
    let value = unsafe { &*(src_ptr as *const Val) };
    if crate::lang::bytecode::param_mask::passes(value, mask as u32, each != 0) {
        return 0;
    }
    let vm_ptr = get_jit_vm_ptr();
    if vm_ptr.is_null() {
        return new_owned_val(Val::err(Val::Str(
            "JIT check_param: no VM available".into(),
        )));
    }
    let vm = unsafe { &mut *vm_ptr };
    let spec = unsafe { &*(spec_ptr as *const Val) };
    use crate::lang::runtime::vm::ParamCheck;
    // A halt halts under an error capture too, as in `check_constraint`.
    match vm.check_param_value(value.clone(), spec, mask as u32) {
        Ok(ParamCheck::Passed) => 0,
        Ok(ParamCheck::Converted(value) | ParamCheck::Failed(value)) => new_owned_val(value),
        Err(err) => vm_runtime_error_to_halt(vm, err),
    }
}

/// JIT helper: a `ProvenArgs` before a call through the VM, whose call entry
/// takes the proofs as it does an interpreted caller's.
unsafe extern "C" fn hot_jit_set_pending_proven(function_id: i64, mask: i64) {
    let vm_ptr = get_jit_vm_ptr();
    if vm_ptr.is_null() {
        return;
    }
    let vm = unsafe { &mut *vm_ptr };
    vm.pending_proven = Some((function_id as FunctionId, mask as u64));
}

/// JIT helper: append an element to a Vec.
/// `vec` - OwnedVal handle to a Val::Vec, which this takes: a Vec nothing else
/// holds is written in place
/// `elem_ptr` - OwnedVal pointer to the value to append
/// Returns an OwnedVal handle to the new Vec.
unsafe extern "C" fn hot_jit_vec_push(vec: i64, elem_ptr: i64) -> i64 {
    let vec_val = unsafe { take_owned_val(vec) };
    let elem_val = unsafe { &*(elem_ptr as *const Val) };
    match vec_val {
        Val::Vec(mut vec) => {
            crate::val::make_mut(&mut vec).push(elem_val.clone());
            new_owned_val(Val::Vec(vec))
        }
        _ => {
            let new_vec = vec![elem_val.clone()];
            new_owned_val(Val::vec(new_vec))
        }
    }
}

/// JIT helper: `items[] value`, as the VM's `VecAppend` does it: a Null
/// target starts a vector.
/// `vec` is a handle this takes, so a Vec nothing else holds is written in
/// place.
/// Returns an OwnedVal handle to the new Vec, or `HALT_SENTINEL` with the
/// interpreter's halt when the target is something else.
unsafe extern "C" fn hot_jit_vec_append(vec: i64, elem_ptr: i64) -> i64 {
    let elem_val = unsafe { &*(elem_ptr as *const Val) };
    let vec_val = unsafe { take_owned_val(vec) };
    match crate::lang::runtime::vm::append_to_vec(vec_val, elem_val.clone()) {
        Ok(appended) => new_owned_val(appended),
        Err(err) => vm_error_to_halt(err),
    }
}

/// JIT helper: string ends_with check for OwnedVal strings.
/// Both args are OwnedVal pointers to Val::Str values.
/// Returns 1 (true) or 0 (false) as i64.
unsafe extern "C" fn hot_jit_str_ends_with(str_ptr: i64, suffix_ptr: i64) -> i64 {
    let str_val = unsafe { &*(str_ptr as *const Val) };
    let suffix_val = unsafe { &*(suffix_ptr as *const Val) };
    match (str_val, suffix_val) {
        (Val::Str(s), Val::Str(suffix)) if s.ends_with(&**suffix) => 1,
        _ => 0,
    }
}

/// JIT helper: runtime type check for OwnedVal values.
/// `val_ptr` - OwnedVal pointer to the value to check
/// `type_path_ptr` - OwnedVal or string const pointer to the expected type path
/// Returns 1 (true) or 0 (false) as i64.
unsafe fn hot_jit_is_type_check_body(val_ptr: i64, type_path_ptr: i64) -> i64 {
    let vm_ptr = get_jit_vm_ptr();
    if vm_ptr.is_null() {
        return 0;
    }
    let vm = unsafe { &mut *vm_ptr };
    let val = unsafe { &*(val_ptr as *const Val) };
    let type_path_val = unsafe { &*(type_path_ptr as *const Val) };
    let Val::Str(expected_type) = type_path_val else {
        return 0;
    };
    // A type defined in terms of itself halts, as in the interpreter.
    match vm.value_is_of_type(val, expected_type) {
        Ok(matches) => i64::from(matches),
        Err(err) => vm_runtime_error_to_halt(vm, err),
    }
}

/// JIT helper: get the type path string for an OwnedVal.
/// Returns an OwnedVal handle to a Val::Str containing the type path.
unsafe extern "C" fn hot_jit_get_type_path(val_ptr: i64) -> i64 {
    let vm_ptr = get_jit_vm_ptr();
    if vm_ptr.is_null() {
        return new_owned_val(Val::Str("".into()));
    }
    let vm = unsafe { &*vm_ptr };
    let val = unsafe { &*(val_ptr as *const Val) };
    let type_path = vm.get_value_type_path(val);
    new_owned_val(Val::Str(type_path.into()))
}

/// JIT helper: look up a variable by name through the VM, for a closure's
/// capture. Returns an OwnedVal handle to the resolved value, or 0 when the
/// name doesn't resolve: `hot_jit_populate_closure` leaves that capture out,
/// as the interpreter does, rather than capturing a Null. `LoadVar` uses the
/// strict variant.
unsafe extern "C" fn hot_jit_lookup_var(name_ptr: i64) -> i64 {
    let vm_ptr = get_jit_vm_ptr();
    if vm_ptr.is_null() {
        return 0;
    }
    let vm = unsafe { &mut *vm_ptr };
    let name_val = unsafe { &*(name_ptr as *const Val) };
    let name = match name_val {
        Val::Str(s) => s.as_ref(),
        _ => return 0,
    };
    match vm.lookup_variable(name) {
        Ok(val) => new_owned_val(val),
        Err(_) => 0,
    }
}

/// JIT helper: strict variable lookup for `LoadVar`. The interpreter halts
/// when `LoadVar` cannot resolve a name (`lookup_variable(..)?`), so the
/// compiled tier must halt too instead of materializing Null — otherwise
/// e.g. a dynamic deep assignment to a fresh variable silently succeeds
/// under JIT where the interpreter raises "Variable not found".
unsafe extern "C" fn hot_jit_lookup_var_required(name_ptr: i64) -> i64 {
    let vm_ptr = get_jit_vm_ptr();
    if vm_ptr.is_null() {
        return new_owned_val(Val::Null);
    }
    let vm = unsafe { &mut *vm_ptr };
    let name_val = unsafe { &*(name_ptr as *const Val) };
    let name: &str = match name_val {
        Val::Str(s) => s.as_ref(),
        _ => return new_owned_val(Val::Null),
    };
    match vm.load_variable(name) {
        Ok(val) => new_owned_val(val),
        Err(err) => vm_runtime_error_to_halt(vm, err),
    }
}

/// JIT helper: look up a variable by name through the VM (for LoadVarOrDefault).
/// Returns an OwnedVal handle to the resolved value, or 0 if not found.
unsafe extern "C" fn hot_jit_lookup_var_or_default(name_ptr: i64) -> i64 {
    let vm_ptr = get_jit_vm_ptr();
    if vm_ptr.is_null() {
        return 0;
    }
    let vm = unsafe { &mut *vm_ptr };
    let name_val = unsafe { &*(name_ptr as *const Val) };
    let name = match name_val {
        Val::Str(s) => s.as_ref(),
        _ => return 0,
    };
    match vm.lookup_variable(name) {
        Ok(val) => new_owned_val(val),
        Err(_) => 0,
    }
}

/// JIT helper: clone a lambda and populate its closure_env with captured variable values.
/// `lambda_ptr` is an OwnedVal pointer to a Val::Box(LambdaInfo).
/// `names_ptr` points to an array of i64 OwnedVal pointers (each a Val::Str).
/// `values_ptr` points to an array of i64 OwnedVal pointers (the captured
/// values), 0 for a name that didn't resolve.
/// `count` is the number of captured variables.
/// Returns an OwnedVal pointer to the new lambda with populated closure_env.
unsafe extern "C" fn hot_jit_populate_closure(
    lambda_ptr: i64,
    names_ptr: *const i64,
    values_ptr: *const i64,
    count: i64,
) -> i64 {
    let lambda_val = unsafe { &*(lambda_ptr as *const Val) };
    if let Val::Box(b) = lambda_val
        && let Some(lambda_info) = b
            .as_any()
            .downcast_ref::<crate::lang::bytecode::LambdaInfo>()
    {
        let mut captured = lambda_info.clone();
        // The compiler's placeholders give way to what this creation
        // captures, as in the interpreter.
        captured.closure_env.clear();
        // And, as in the interpreter, the lambda's calls look names up in
        // the frames it was created in, not in those of whoever calls it:
        // a local function it calls reads its definer's variables there.
        let vm_ptr = get_jit_vm_ptr();
        if !vm_ptr.is_null() {
            captured.defining_frame = unsafe { &*vm_ptr }.current_frame_link();
        }
        let n = count as usize;
        for i in 0..n {
            let name_raw = unsafe { *names_ptr.add(i) };
            let value_raw = unsafe { *values_ptr.add(i) };
            let name_val = unsafe { &*(name_raw as *const Val) };
            // A name that didn't resolve stays uncaptured (see
            // `hot_jit_lookup_var`), but for the function this lambda is
            // created in, whose closure the running call has.
            if value_raw == 0 {
                if let Val::Str(name) = name_val
                    && !vm_ptr.is_null()
                    && let Some(own_closure) = unsafe { &*vm_ptr }.running_closure(name)
                {
                    captured.closure_env.insert(name.to_string(), own_closure);
                }
                continue;
            }
            let value_val = unsafe { &*(value_raw as *const Val) };
            if let Val::Str(name) = name_val {
                captured
                    .closure_env
                    .insert(name.to_string(), value_val.clone());
            }
        }
        // A closure made before a declaration its code reaches holds the
        // call's record of its declarations, as in the interpreter.
        if !vm_ptr.is_null() {
            unsafe { &mut *vm_ptr }.join_family(&mut captured);
        }
        return new_owned_val(Val::Box(Box::new(captured)));
    }
    // The caller owns what this returns.
    unsafe { hot_jit_clone_owned_val(lambda_ptr) }
}

/// JIT helper: string starts-with check (mirrors hot_jit_str_ends_with).
unsafe extern "C" fn hot_jit_str_starts_with(str_ptr: i64, prefix_ptr: i64) -> i64 {
    let str_val = unsafe { &*(str_ptr as *const Val) };
    let prefix_val = unsafe { &*(prefix_ptr as *const Val) };
    match (str_val, prefix_val) {
        (Val::Str(s), Val::Str(prefix)) if s.starts_with(&**prefix) => 1,
        _ => 0,
    }
}

/// JIT helper: dynamic dot access (property access with runtime key).
/// `obj_ptr` - OwnedVal pointer to the object
/// `key_ptr` - OwnedVal pointer to the key (Str for maps, Int for vecs)
/// Returns OwnedVal handle to the result.
unsafe fn hot_jit_dynamic_dot_access_body(obj_ptr: i64, key_ptr: i64, take: i64) -> i64 {
    if let Some(part) = unsafe { take_part_of_handle(obj_ptr, key_ptr, take) } {
        return part;
    }
    let vm_ptr = get_jit_vm_ptr();
    if vm_ptr.is_null() {
        return new_owned_val(Val::err(Val::Str(
            "JIT dynamic_dot_access: no VM available".into(),
        )));
    }
    let vm = unsafe { &mut *vm_ptr };
    let obj_val = unsafe { &*(obj_ptr as *const Val) };
    let key_val = unsafe { &*(key_ptr as *const Val) };
    let result = match vm.access_dynamic_property(obj_val, key_val) {
        Ok(value) => value,
        Err(err) => return vm_runtime_error_to_halt(vm, err),
    };
    new_owned_val(result)
}

/// JIT helper: dynamic dot set (property assignment with runtime key).
/// `obj` - OwnedVal handle to the object (Map or Vec), which this takes: an
/// object nothing else holds is written in place
/// `key_ptr` - OwnedVal pointer to the key
/// `val_ptr` - OwnedVal pointer to the value
/// `back` - nonzero for a deep path's write-back (see `Instruction::DotSet`)
/// Returns OwnedVal handle to the modified object.
unsafe fn hot_jit_dynamic_dot_set_body(obj: i64, key_ptr: i64, val_ptr: i64, back: i64) -> i64 {
    let mut object = unsafe { take_owned_val(obj) };
    let vm_ptr = get_jit_vm_ptr();
    if vm_ptr.is_null() {
        return new_owned_val(Val::err(Val::Str(
            "JIT dynamic_dot_set: no VM available".into(),
        )));
    }
    let vm = unsafe { &mut *vm_ptr };
    let key_val = unsafe { &*(key_ptr as *const Val) };
    let new_value = unsafe { &*(val_ptr as *const Val) };
    if back != 0 && crate::lang::runtime::vm::is_failed_update(new_value) {
        return new_owned_val(new_value.clone());
    }
    match vm.set_dynamic_property(&mut object, key_val, new_value.clone()) {
        Ok(()) => new_owned_val(object),
        Err(err) => vm_runtime_error_to_halt(vm, err),
    }
}

/// JIT helper: static dot set (property assignment with constant key).
/// `obj` - OwnedVal handle to the object, which this takes: an object nothing
/// else holds is written in place
/// `key_ptr` - OwnedVal pointer to the key (Val::Str or Val::Int)
/// `val_ptr` - OwnedVal pointer to the value
/// `back` - nonzero for a deep path's write-back (see `Instruction::DotSet`)
/// Returns OwnedVal handle to the modified object.
unsafe fn hot_jit_dot_set_body(obj: i64, key_ptr: i64, val_ptr: i64, back: i64) -> i64 {
    let vm_ptr = get_jit_vm_ptr();
    if vm_ptr.is_null() {
        return obj;
    }
    let mut object = unsafe { take_owned_val(obj) };
    let vm = unsafe { &mut *vm_ptr };
    let new_value = unsafe { &*(val_ptr as *const Val) };
    if back != 0 && crate::lang::runtime::vm::is_failed_update(new_value) {
        return new_owned_val(new_value.clone());
    }
    let key = unsafe { &*(key_ptr as *const Val) };
    match vm.set_constant_property(&mut object, key, new_value.clone()) {
        Ok(()) => new_owned_val(object),
        Err(err) => vm_runtime_error_to_halt(vm, err),
    }
}

/// JIT helper: make vec with spread elements.
/// `args_ptr` - pointer to array of (kind: i64, raw: i64) pairs
/// `args_count` - number of elements
/// `spread_mask` - bitmask of which elements should be spread
/// Returns OwnedVal handle to the resulting Vec, or `HALT_SENTINEL` when a
/// spread makes it larger than a collection may be.
unsafe extern "C" fn hot_jit_make_vec_with_spread(
    args_ptr: *const i64,
    args_count: i64,
    spread_mask: i64,
) -> i64 {
    let count = args_count as usize;
    let mask = spread_mask as u64;
    let mut elements = crate::val::ValVec::from(Vec::new());
    let mut too_large = None;
    for i in 0..count {
        let kind = unsafe { *args_ptr.add(i * 2) };
        let raw = unsafe { *args_ptr.add(i * 2 + 1) };
        let val = unsafe { decode_helper_val(kind, raw) };
        if (mask >> i) & 1 == 1 {
            match val {
                // A leading spread (`[...items, x]`) keeps its own storage
                // when nothing else holds it, as in the interpreter: the
                // code gave its register up (`HELPER_VAL_KIND_OWNED_TAKE`).
                Val::Vec(inner) if elements.is_empty() => {
                    crate::val::note_write(&inner);
                    elements = Arc::unwrap_or_clone(inner);
                }
                Val::Vec(inner) => {
                    match crate::lang::runtime::vm::check_spread_size(elements.len(), inner.len()) {
                        Ok(()) => elements.extend(Arc::unwrap_or_clone(inner)),
                        // The elements after this one may be handles to
                        // release, so the loop goes on.
                        Err(err) => {
                            too_large.get_or_insert(err);
                        }
                    }
                }
                Val::Null => {}
                other => elements.push(other),
            }
        } else {
            elements.push(val);
        }
    }
    match too_large {
        None => new_owned_val(Val::Vec(Arc::new(elements))),
        Some(err) => vm_error_to_halt(err),
    }
}

/// JIT helper: store a value in a global namespace variable.
/// `ns_ptr` - OwnedVal pointer to namespace name (Val::Str)
/// `name_ptr` - OwnedVal pointer to variable name (Val::Str)
/// `val_ptr` - OwnedVal pointer to the value
unsafe extern "C" fn hot_jit_store_global(ns_ptr: i64, name_ptr: i64, val_ptr: i64) {
    let vm_ptr = get_jit_vm_ptr();
    if vm_ptr.is_null() {
        return;
    }
    let vm = unsafe { &mut *vm_ptr };
    let ns_val = unsafe { &*(ns_ptr as *const Val) };
    let name_val = unsafe { &*(name_ptr as *const Val) };
    let value = unsafe { &*(val_ptr as *const Val) }.clone();
    if let (Val::Str(ns), Val::Str(name)) = (ns_val, name_val) {
        vm.insert_namespace_var(ns, name.to_string(), value);
    }
}

/// JIT helper: set the VM's current namespace.
/// `ns_ptr` - OwnedVal pointer to namespace name (Val::Str)
unsafe extern "C" fn hot_jit_set_namespace(ns_ptr: i64) {
    let vm_ptr = get_jit_vm_ptr();
    if vm_ptr.is_null() {
        return;
    }
    let vm = unsafe { &mut *vm_ptr };
    let ns_val = unsafe { &*(ns_ptr as *const Val) };
    if let Val::Str(ns) = ns_val {
        vm.current_namespace = ns.to_string();
        let _ = vm.ensure_namespace_has_ns_variable(ns.as_ref());
    }
}

/// JIT helper: call a native/hotlib function by function_id.
/// Resolves the function name from the program and calls it through the VM.
/// Returns OwnedVal handle to the result.
unsafe fn hot_jit_call_native_body(function_id: i64, args_ptr: *const i64, args_count: i64) -> i64 {
    let vm_ptr = get_jit_vm_ptr();
    if vm_ptr.is_null() {
        return new_owned_val(Val::err(Val::Str("no VM available".into())));
    }
    let vm = unsafe { &mut *vm_ptr };
    let count = args_count as usize;
    let mut args = Vec::with_capacity(count);
    for i in 0..count {
        let kind = unsafe { *args_ptr.add(i * 2) };
        let raw = unsafe { *args_ptr.add(i * 2 + 1) };
        args.push(unsafe { decode_helper_val(kind, raw) });
    }
    let func_info = match vm.program.functions.get(function_id as usize) {
        Some(info) => info,
        None => {
            let msg = format!("Invalid function ID: {}", function_id);
            return new_owned_val(Val::err(Val::from(msg)));
        }
    };
    let function_name = format!("{}/{}", func_info.namespace, func_info.name);
    // Prepared as the interpreter's CallNative prepares them, so a consumed
    // Err halts with the same message.
    let target = crate::lang::runtime::vm::CallTarget::Native(&function_name);
    let args = match vm.prepare_call_args(target, args) {
        Ok(args) => args,
        Err(e) => return vm_error_to_owned_val(e, vm.error_capture_active),
    };
    match vm.call_hotlib_function(&function_name, &args) {
        Ok(v) => new_owned_val(v),
        Err(e) => vm_error_to_owned_val(e, vm.error_capture_active),
    }
}

/// JIT helper: create a function value from a function_id.
/// Returns OwnedVal handle to the function value.
unsafe extern "C" fn hot_jit_define_function(function_id: i64) -> i64 {
    let vm_ptr = get_jit_vm_ptr();
    if vm_ptr.is_null() {
        return new_owned_val(Val::Null);
    }
    let vm = unsafe { &mut *vm_ptr };
    let func_val = vm.create_user_function_value(&function_id.to_string());
    new_owned_val(func_val)
}

/// JIT helper: load a scoped variable by name at a specific scope depth.
/// Returns OwnedVal handle to the value, or error.
unsafe extern "C" fn hot_jit_load_scoped(name_ptr: i64, scope_depth: i64) -> i64 {
    let vm_ptr = get_jit_vm_ptr();
    if vm_ptr.is_null() {
        return new_owned_val(Val::Null);
    }
    let vm = unsafe { &*vm_ptr };
    let name_val = unsafe { &*(name_ptr as *const Val) };
    let name = match name_val {
        Val::Str(s) => s.as_ref(),
        _ => return new_owned_val(Val::Null),
    };
    match vm.lookup_variable_at_depth(name, scope_depth as usize) {
        Some(val) => new_owned_val(val),
        None => new_owned_val(Val::Null),
    }
}

/// JIT helper: capture a variable from a specific scope depth (same as load_scoped).
unsafe extern "C" fn hot_jit_capture_var(name_ptr: i64, scope_depth: i64) -> i64 {
    unsafe { hot_jit_load_scoped(name_ptr, scope_depth) }
}

/// JIT helper: compute length of a Vec, Str, Map, or Bytes value.
/// Takes an OwnedVal pointer and returns the length as an i64 Int, or -1
/// when the value isn't a collection (see `hot_jit_length_value`).
unsafe extern "C" fn hot_jit_length(val_ptr: i64) -> i64 {
    let val = ok_payload(unsafe { &*(val_ptr as *const Val) });
    crate::lang::hot::coll::collection_length(val).map_or(-1, |len| len as i64)
}

/// JIT helper: `length` of an OwnedVal as the interpreter gives it: an
/// OwnedVal Int, or the Err `length` gives a value that isn't a collection.
unsafe extern "C" fn hot_jit_length_value(val_ptr: i64) -> i64 {
    let val = ok_payload(unsafe { &*(val_ptr as *const Val) });
    let result = match crate::lang::hot::coll::length(std::slice::from_ref(val)) {
        crate::lang::hot::r#type::HotResult::Ok(len) => len,
        crate::lang::hot::r#type::HotResult::Err(err) => {
            core_native_refusal("length", std::slice::from_ref(val), err)
        }
    };
    new_owned_val(result)
}

/// JIT helper: check if an OwnedVal is Val::Null. Returns 1 if null, 0 otherwise.
unsafe extern "C" fn hot_jit_is_null(val_ptr: i64) -> i64 {
    if val_ptr == 0 {
        return 1;
    }
    let val = ok_payload(unsafe { &*(val_ptr as *const Val) });
    if matches!(val, Val::Null) { 1 } else { 0 }
}

/// The value an argument consumes to: an Ok's payload, anything else as is.
/// (An Err never gets here: `hot_jit_check_consumable` halts on it first.)
fn ok_payload(val: &Val) -> &Val {
    if let Val::Map(map) = val
        && crate::val::is_result_wrapper(map, "::hot::type/Result.Ok")
    {
        return map.get(&Val::from("$val")).unwrap_or(&Val::Null);
    }
    val
}

/// JIT helper: consuming an Err argument halts, as at an interpreted call.
/// Returns HALT_SENTINEL (with the halt recorded) for an Err, 0 otherwise.
/// `name_ptr` is an OwnedVal `Val::Str` naming the core function, for the
/// halt message.
unsafe extern "C" fn hot_jit_check_consumable(val_ptr: i64, name_ptr: i64) -> i64 {
    if val_ptr == 0 {
        return 0;
    }
    let val = unsafe { &*(val_ptr as *const Val) };
    if !val.is_err() {
        return 0;
    }
    let vm_ptr = get_jit_vm_ptr();
    if vm_ptr.is_null() {
        return 0;
    }
    let vm = unsafe { &mut *vm_ptr };
    let core = match unsafe { &*(name_ptr as *const Val) } {
        Val::Str(name) => name.to_string(),
        _ => String::new(),
    };
    let err = vm.consume_err_for_core(&core, 0, val);
    vm_runtime_error_to_halt(vm, err)
}

/// Call a function by name through the VM. Used when the function isn't in
/// program.functions (e.g., built-in type constructors like Vec, Str, etc.).
/// `name_ptr` is an OwnedVal pointer to the callee: a `Val::Str` name, a
/// `FunctionRef` (what a function value is), or a lambda.
unsafe fn hot_jit_call_vm_by_name_body(
    name_ptr: i64,
    args_ptr: *const i64,
    args_count: i64,
) -> i64 {
    let vm_ptr = get_jit_vm_ptr();
    if vm_ptr.is_null() {
        return new_owned_val(Val::err(Val::Str("no VM available".into())));
    }
    let vm = unsafe { &mut *vm_ptr };
    let count = args_count as usize;

    let name_val_ptr = name_ptr as *const Val;
    let name_val = unsafe { &*name_val_ptr };

    let mut args = Vec::with_capacity(count);
    for i in 0..count {
        let kind = unsafe { *args_ptr.add(i * 2) };
        let raw = unsafe { *args_ptr.add(i * 2 + 1) };
        args.push(unsafe { decode_helper_val(kind, raw) });
    }

    let error_capture = vm.error_capture_active;
    let target = crate::lang::runtime::vm::CallTarget::Value(name_val);
    let args = match vm.prepare_call_args(target, args) {
        Ok(args) => args,
        Err(err) => return vm_error_to_owned_val(err, error_capture),
    };

    match name_val {
        // A name, called as an interpreted call calls it, with the arguments
        // as they are: those the code gave up are the callee's alone.
        Val::Str(_) => match vm.call_function_val_owned(name_val.clone(), args) {
            Ok(result) => new_owned_val(result),
            Err(err) => vm_error_to_owned_val(err, error_capture),
        },
        Val::Box(b) => {
            if b.as_any()
                .downcast_ref::<crate::lang::bytecode::LambdaInfo>()
                .is_some()
            {
                // The lambda's compiled code when it has some, with the
                // arguments as they are; else the interpreter. The handle
                // the code holds keeps the lambda alive across the call.
                let args = match vm.try_jit_lambda_call_given(name_val, args, None) {
                    Ok(Ok(result)) => return new_owned_val(result),
                    Ok(Err(args)) => args,
                    Err(err) => return vm_error_to_owned_val(err, error_capture),
                };
                match vm.execute_lambda_args(name_val, args.into()) {
                    Ok(result) => new_owned_val(result),
                    Err(err) => vm_error_to_owned_val(err, error_capture),
                }
            } else if b
                .as_any()
                .downcast_ref::<crate::lang::runtime::function_ref::FunctionRef>()
                .is_some()
            {
                // Enum-variant constructors (e.g. ::hot::type/Result.Err from
                // the err() wrapper) and other by-name targets reach compiled
                // code as FunctionRef boxes; dispatch by name exactly like the
                // interpreter does.
                match vm.call_function_val_owned(name_val.clone(), args) {
                    Ok(result) => new_owned_val(result),
                    Err(err) => vm_error_to_owned_val(err, error_capture),
                }
            } else {
                call_value(vm, name_val, &args, error_capture)
            }
        }
        // A typed `Fn` or a function alias, or a value that isn't a function,
        // which gives the interpreter's Err.
        _ => call_value(vm, name_val, &args, error_capture),
    }
}

/// Call `function` as the interpreter calls a value.
fn call_value(vm: &mut VirtualMachine, function: &Val, args: &[Val], error_capture: bool) -> i64 {
    match vm.call_function_value(function, args) {
        Ok(result) => new_owned_val(result),
        Err(err) => vm_error_to_owned_val(err, error_capture),
    }
}

/// Trampoline for `CallWithSpread`: like `hot_jit_call_vm_by_name` but applies
/// a spread_mask to expand Vec arguments before calling.
unsafe fn hot_jit_call_with_spread_body(
    name_ptr: i64,
    args_ptr: *const i64,
    args_count: i64,
    spread_mask: i64,
) -> i64 {
    let vm_ptr = get_jit_vm_ptr();
    if vm_ptr.is_null() {
        return new_owned_val(Val::err(Val::Str("no VM available".into())));
    }
    let vm = unsafe { &mut *vm_ptr };
    let count = args_count as usize;
    let mask = spread_mask as u64;

    let error_capture = vm.error_capture_active;
    let given: Vec<Val> = (0..count)
        .map(|i| {
            let kind = unsafe { *args_ptr.add(i * 2) };
            let raw = unsafe { *args_ptr.add(i * 2 + 1) };
            unsafe { decode_helper_val(kind, raw) }
        })
        .collect();

    // The callee is whatever the register held: a name, a FunctionRef, or a
    // closure, which has no name to look up. Its arguments are prepared as
    // the interpreter's `CallWithSpread` prepares them.
    let function_val = unsafe { &*(name_ptr as *const Val) }.clone();
    let expanded_args = match vm.spread_call_args(&function_val, given, |i| (mask >> i) & 1 == 1) {
        Ok(args) => args,
        Err(err) => return vm_error_to_owned_val(err, error_capture),
    };
    match vm.call_register_value(function_val, expanded_args) {
        Ok(result) => new_owned_val(result),
        Err(err) => vm_error_to_owned_val(err, error_capture),
    }
}

fn declare_jit_helpers(
    module: &mut JITModule,
    func: &mut cranelift_codegen::ir::Function,
    ptr_ty: Type,
) -> Result<JitHelperRefs, String> {
    let copy_dec = declare_helper_func(
        module,
        func,
        ptr_ty,
        "hot_jit_copy_dec",
        &[ptr_ty, ptr_ty],
        &[],
    )?;
    let numeric_out = &[ptr_ty, types::I64, types::I64, types::I64, types::I64];
    let numeric_cmp = &[types::I64, types::I64, types::I64, types::I64];
    let owned_arg = &[types::I64];
    Ok(JitHelperRefs {
        copy_dec,
        add_numeric: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_add_numeric",
            numeric_out,
            &[types::I64],
        )?,
        sub_numeric: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_sub_numeric",
            numeric_out,
            &[types::I64],
        )?,
        mul_numeric: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_mul_numeric",
            numeric_out,
            &[types::I64],
        )?,
        div_numeric: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_div_numeric",
            numeric_out,
            &[types::I64],
        )?,
        mod_numeric: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_mod_numeric",
            numeric_out,
            &[types::I64],
        )?,
        ne_numeric: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_ne_numeric",
            numeric_cmp,
            &[types::I64],
        )?,
        eq_numeric: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_eq_numeric",
            numeric_cmp,
            &[types::I64],
        )?,
        eq_general: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_eq_general",
            numeric_cmp,
            &[types::I64],
        )?,
        eq_value: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_eq_value",
            numeric_cmp,
            &[types::I64],
        )?,
        gt_numeric: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_gt_numeric",
            numeric_cmp,
            &[types::I64],
        )?,
        gte_numeric: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_gte_numeric",
            numeric_cmp,
            &[types::I64],
        )?,
        lt_numeric: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_lt_numeric",
            numeric_cmp,
            &[types::I64],
        )?,
        lte_numeric: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_lte_numeric",
            numeric_cmp,
            &[types::I64],
        )?,
        truthy_general: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_truthy_general",
            &[types::I64, types::I64],
            &[types::I64],
        )?,
        clone_owned_val: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_clone_owned_val",
            owned_arg,
            &[types::I64],
        )?,
        drop_owned_val: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_drop_owned_val",
            owned_arg,
            &[],
        )?,
        call_vm: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_call_vm",
            &[types::I64, ptr_ty, types::I64, types::I64],
            &[types::I64],
        )?,
        call_vm_local: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_call_vm_local",
            &[types::I64, ptr_ty, types::I64, types::I64],
            &[types::I64],
        )?,
        tail_call_vm: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_tail_call_vm",
            &[types::I64, ptr_ty, types::I64, types::I64],
            &[types::I64],
        )?,
        tail_call_vm_local: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_tail_call_vm_local",
            &[types::I64, ptr_ty, types::I64, types::I64],
            &[types::I64],
        )?,
        call_halted: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_call_halted",
            &[types::I64],
            &[types::I64],
        )?,
        binop_general: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_binop_general",
            &[types::I64, types::I64, types::I64, types::I64, types::I64],
            &[types::I64],
        )?,
        cmp_general: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_cmp_general",
            &[types::I64, types::I64, types::I64, types::I64, types::I64],
            &[types::I64],
        )?,
        order_general: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_order_general",
            &[types::I64, types::I64, types::I64, types::I64, types::I64],
            &[types::I64],
        )?,
        is_err: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_is_err",
            &[types::I64],
            &[types::I64],
        )?,
        poll_cancel: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_poll_cancel",
            &[],
            &[types::I64],
        )?,
        failure_err: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_failure_err",
            &[],
            &[types::I64],
        )?,
        consume_err: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_consume_err",
            &[types::I64, types::I64, types::I64, types::I64],
            &[types::I64],
        )?,
        owned_raw_arg: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_owned_raw_arg",
            &[types::I64, types::I64, types::I64, types::I64, ptr_ty],
            &[types::I64],
        )?,
        self_call_owned_arg: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_self_call_owned_arg",
            &[types::I64, types::I64, types::I64, types::I64],
            &[types::I64],
        )?,
        call_vm_by_name: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_call_vm_by_name",
            &[types::I64, types::I64, types::I64, types::I64],
            &[types::I64],
        )?,
        promote_to_owned: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_promote_to_owned",
            &[types::I64, types::I64],
            &[types::I64],
        )?,
        make_vec: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_make_vec",
            &[ptr_ty, types::I64],
            &[types::I64],
        )?,
        make_map: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_make_map",
            &[ptr_ty, types::I64],
            &[types::I64],
        )?,
        run_fused_pipeline: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_run_fused_pipeline",
            &[types::I64, ptr_ty, types::I64],
            &[types::I64],
        )?,
        take_owned_int: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_take_owned_int",
            &[types::I64],
            &[types::I64],
        )?,
        call_lib: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_call_lib",
            &[types::I64, types::I64],
            &[types::I64],
        )?,
        call_lib_take: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_call_lib_take",
            &[types::I64, types::I64],
            &[types::I64],
        )?,
        dot_access: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_dot_access",
            &[types::I64, types::I64, types::I64],
            &[types::I64],
        )?,
        dot_access_or_default: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_dot_access_or_default",
            &[types::I64, types::I64, types::I64, types::I64],
            &[types::I64],
        )?,
        merge_maps: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_merge_maps",
            &[types::I64, types::I64],
            &[types::I64],
        )?,
        template_interpolate: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_template_interpolate",
            &[ptr_ty, types::I64],
            &[types::I64],
        )?,
        extract_inner_val: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_extract_inner_val",
            &[types::I64],
            &[types::I64],
        )?,
        ensure_result: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_ensure_result",
            &[types::I64],
            &[types::I64],
        )?,
        consume_subject: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_consume_subject",
            &[types::I64],
            &[types::I64],
        )?,
        set_element: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_set_element",
            &[types::I64, types::I64, types::I64],
            &[types::I64],
        )?,
        construct_typed: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_construct_typed",
            &[types::I64, types::I64],
            &[types::I64],
        )?,
        lookup_var: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_lookup_var",
            &[types::I64],
            &[types::I64],
        )?,
        lookup_var_required: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_lookup_var_required",
            &[types::I64],
            &[types::I64],
        )?,
        vec_push: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_vec_push",
            &[types::I64, types::I64],
            &[types::I64],
        )?,
        get_type_path: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_get_type_path",
            &[types::I64],
            &[types::I64],
        )?,
        is_type_check: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_is_type_check",
            &[types::I64, types::I64],
            &[types::I64],
        )?,
        str_ends_with: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_str_ends_with",
            &[types::I64, types::I64],
            &[types::I64],
        )?,
        lookup_var_or_default: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_lookup_var_or_default",
            &[types::I64],
            &[types::I64],
        )?,
        call_with_spread: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_call_with_spread",
            &[types::I64, types::I64, types::I64, types::I64],
            &[types::I64],
        )?,
        populate_closure: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_populate_closure",
            &[types::I64, types::I64, types::I64, types::I64],
            &[types::I64],
        )?,
        dynamic_dot_access: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_dynamic_dot_access",
            &[types::I64, types::I64, types::I64],
            &[types::I64],
        )?,
        dynamic_dot_set: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_dynamic_dot_set",
            &[types::I64, types::I64, types::I64, types::I64],
            &[types::I64],
        )?,
        dot_set: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_dot_set",
            &[types::I64, types::I64, types::I64, types::I64],
            &[types::I64],
        )?,
        make_vec_with_spread: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_make_vec_with_spread",
            &[types::I64, types::I64, types::I64],
            &[types::I64],
        )?,
        store_global: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_store_global",
            &[types::I64, types::I64, types::I64],
            &[],
        )?,
        set_namespace: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_set_namespace",
            &[types::I64],
            &[],
        )?,
        check_constraint: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_check_constraint",
            &[types::I64, types::I64, types::I64],
            &[types::I64],
        )?,
        check_param: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_check_param",
            &[types::I64, types::I64, types::I64, types::I64],
            &[types::I64],
        )?,
        set_pending_proven: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_set_pending_proven",
            &[types::I64, types::I64],
            &[],
        )?,
        str_starts_with: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_str_starts_with",
            &[types::I64, types::I64],
            &[types::I64],
        )?,
        call_native: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_call_native",
            &[types::I64, types::I64, types::I64],
            &[types::I64],
        )?,
        define_function: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_define_function",
            &[types::I64],
            &[types::I64],
        )?,
        load_scoped: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_load_scoped",
            &[types::I64, types::I64],
            &[types::I64],
        )?,
        capture_var: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_capture_var",
            &[types::I64, types::I64],
            &[types::I64],
        )?,
        length: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_length",
            &[types::I64],
            &[types::I64],
        )?,
        length_value: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_length_value",
            &[types::I64],
            &[types::I64],
        )?,
        vec_append: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_vec_append",
            &[types::I64, types::I64],
            &[types::I64],
        )?,
        is_null: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_is_null",
            &[types::I64],
            &[types::I64],
        )?,
        check_consumable: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_check_consumable",
            &[types::I64, types::I64],
            &[types::I64],
        )?,
        flow_begin: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_flow_begin",
            &[types::I64],
            &[],
        )?,
        flow_end: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_flow_end",
            &[types::I64, types::I64],
            &[],
        )?,
        flow_branch: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_flow_branch",
            &[types::I64],
            &[],
        )?,
        flow_unwind: declare_helper_func(
            module,
            func,
            ptr_ty,
            "hot_jit_flow_unwind",
            &[types::I64],
            &[],
        )?,
    })
}

fn declare_helper_func(
    module: &mut JITModule,
    func: &mut cranelift_codegen::ir::Function,
    _ptr_ty: Type,
    name: &str,
    params: &[Type],
    returns: &[Type],
) -> Result<FuncRef, String> {
    let mut sig = module.make_signature();
    for param in params {
        sig.params.push(AbiParam::new(*param));
    }
    for ret in returns {
        sig.returns.push(AbiParam::new(*ret));
    }
    let func_id = module
        .declare_function(name, Linkage::Import, &sig)
        .map_err(|e| e.to_string())?;
    Ok(module.declare_func_in_func(func_id, func))
}

unsafe fn decode_numeric_val(kind: i64, raw: i64) -> Val {
    match kind {
        NUMERIC_KIND_INT => Val::Int(raw),
        NUMERIC_KIND_DEC => Val::Dec(unsafe { *(raw as *const D256) }),
        NUMERIC_KIND_OWNED => {
            if raw == 0 {
                return Val::Null;
            }
            let ptr = raw as *const Val;
            unsafe { Arc::increment_strong_count(ptr) };
            let arc = unsafe { Arc::from_raw(ptr) };
            (*arc).clone()
        }
        _ => Val::Null,
    }
}

/// Apply the strict-argument law to a JIT-lowered intrinsic operand, exactly
/// as the interpreter does at call boundaries: Result.Ok auto-unwraps to its
/// inner value; Result.Err sets the VM failure state (the halt) and errs
/// with the message. The caller reports through its own error channel; the
/// failure state makes the enclosing frame's boundary observe the halt
/// (the documented Ok-but-failed JIT-frame pattern). Non-Result values pass
/// through untouched, keeping the pure-numeric fast path unchanged.
fn strict_prepare_operand(val: Val, core: &str, index: usize) -> Result<Val, String> {
    if !val.is_ok() && !val.is_err() {
        return Ok(val);
    }
    let vm_ptr = get_jit_vm_ptr();
    if vm_ptr.is_null() {
        return Ok(val);
    }
    let vm = unsafe { &mut *vm_ptr };
    if val.is_err() {
        return Err(vm.consume_err_for_core(core, index, &val).to_string());
    }
    vm.unwrap_result_if_ok(&val).map_err(|e| e.to_string())
}

/// Decode a lowered binary intrinsic's operands with `strict_prepare_operand`
/// applied to each.
unsafe fn decode_strict_operands(
    core: &str,
    left_kind: i64,
    left_raw: i64,
    right_kind: i64,
    right_raw: i64,
) -> Result<[Val; 2], String> {
    Ok([
        strict_prepare_operand(unsafe { decode_numeric_val(left_kind, left_raw) }, core, 0)?,
        strict_prepare_operand(
            unsafe { decode_numeric_val(right_kind, right_raw) },
            core,
            1,
        )?,
    ])
}

/// Write the result of a numeric operation to the output pointer.
/// Returns 0 on success, or a non-zero OwnedVal error pointer on failure.
fn write_numeric_result(
    result_ptr: *mut D256,
    core: &str,
    args: &[Val],
    result: crate::lang::hot::r#type::HotResult<Val>,
) -> i64 {
    let answer = match result {
        crate::lang::hot::r#type::HotResult::Ok(answer) => answer,
        crate::lang::hot::r#type::HotResult::Err(err) => core_native_refusal(core, args, err),
    };
    match answer {
        Val::Dec(dec) => unsafe {
            *result_ptr = dec;
            0
        },
        Val::Int(value) => unsafe {
            *result_ptr = D256::from(value);
            0
        },
        // An Err value, such as `Division by zero`, is the op's result.
        other if other.is_err() => new_owned_val(other),
        other => new_owned_val(Val::err(Val::Str(
            format!("numeric operation returned unexpected type: {:?}", other).into(),
        ))),
    }
}

/// What a core function whose native refused its arguments answers for
/// them: hot-std's function, which names the parameter
/// (`ConstraintError.Violation`) as the interpreter reports it, or takes a
/// value the native can't, such as a numeric newtype. A halt there leaves
/// the native's Err.
fn core_native_refusal(core: &str, args: &[Val], native_err: Val) -> Val {
    let vm_ptr = get_jit_vm_ptr();
    if vm_ptr.is_null() {
        return Val::err(native_err);
    }
    let vm = unsafe { &mut *vm_ptr };
    vm.core_native_refusal(core, args, native_err.clone())
        .unwrap_or_else(|_| Val::err(native_err))
}

/// `core_native_refusal` as an OwnedVal handle, or `HALT_SENTINEL` when
/// hot-std's function halts.
fn core_native_refusal_handle(core: &str, args: &[Val], native_err: Val) -> i64 {
    let vm_ptr = get_jit_vm_ptr();
    if vm_ptr.is_null() {
        return new_owned_val(Val::err(native_err));
    }
    let vm = unsafe { &mut *vm_ptr };
    match vm.core_native_refusal(core, args, native_err) {
        Ok(answer) => new_owned_val(answer),
        Err(err) => vm_runtime_error_to_halt(vm, err),
    }
}

fn eval_numeric_cmp(
    cmp: fn(&[Val]) -> crate::lang::hot::r#type::HotResult<Val>,
    core: &str,
    left_kind: i64,
    left_raw: i64,
    right_kind: i64,
    right_raw: i64,
) -> i64 {
    let args =
        match unsafe { decode_strict_operands(core, left_kind, left_raw, right_kind, right_raw) } {
            Ok(args) => args,
            // Failure state is set; the emitted sentinel check routes the
            // frame to its error return.
            Err(_) => return HALT_SENTINEL,
        };
    match cmp(&args) {
        crate::lang::hot::r#type::HotResult::Ok(Val::Bool(result)) => {
            if result {
                1
            } else {
                0
            }
        }
        crate::lang::hot::r#type::HotResult::Ok(v) => {
            if v.is_truthy() {
                1
            } else {
                0
            }
        }
        crate::lang::hot::r#type::HotResult::Err(_) => 0,
    }
}

fn encode_special_string_const(s: &str) -> Option<i64> {
    match s {
        "::hot::type/Null" => Some(TYPE_TOKEN_NULL),
        "::hot::type/Int" => Some(TYPE_TOKEN_INT),
        "::hot::type/Bool" => Some(TYPE_TOKEN_BOOL),
        "::hot::type/Dec" => Some(TYPE_TOKEN_DEC),
        _ => None,
    }
}

/// The type name a type token stands for (see `encode_special_string_const`).
fn type_token_name(token: i64) -> Option<&'static str> {
    match token {
        TYPE_TOKEN_NULL => Some("::hot::type/Null"),
        TYPE_TOKEN_INT => Some("::hot::type/Int"),
        TYPE_TOKEN_BOOL => Some("::hot::type/Bool"),
        TYPE_TOKEN_DEC => Some("::hot::type/Dec"),
        _ => None,
    }
}

fn raw_type_token(kind: RawKind) -> Result<i64, String> {
    match kind {
        RawKind::Null => Ok(TYPE_TOKEN_NULL),
        RawKind::Int => Ok(TYPE_TOKEN_INT),
        RawKind::Bool => Ok(TYPE_TOKEN_BOOL),
        RawKind::Dec => Ok(TYPE_TOKEN_DEC),
        RawKind::OwnedVal | RawKind::TypeTag | RawKind::StringConst => {
            Err(format!("JIT type tags are unsupported for {:?}", kind))
        }
    }
}

/// The result of a VM call that failed. Under an error capture the error is
/// captured as `{error: message}`; otherwise it halts, as the interpreter's
/// error unwinds the calling frame: an Err value is a call's result, never
/// its failure.
fn vm_error_to_owned_val(err: VmError, error_capture_active: bool) -> i64 {
    if error_capture_active {
        let mut m = ValIndexMap::default();
        m.insert(Val::from("error"), Val::from(err.to_string()));
        return new_owned_val(Val::map(m));
    }
    let vm_ptr = get_jit_vm_ptr();
    if vm_ptr.is_null() {
        return new_owned_val(Val::err(Val::Str(err.to_string().into())));
    }
    vm_runtime_error_to_halt(unsafe { &*vm_ptr }, err)
}

/// `vm_runtime_error_to_halt` for a helper that has no VM at hand.
fn vm_error_to_halt(err: VmError) -> i64 {
    let vm_ptr = get_jit_vm_ptr();
    if vm_ptr.is_null() {
        return new_owned_val(Val::err(Val::Str(err.to_string().into())));
    }
    vm_runtime_error_to_halt(unsafe { &*vm_ptr }, err)
}

unsafe extern "C" fn hot_jit_poll_cancel() -> i64 {
    let vm_ptr = get_jit_vm_ptr();
    if vm_ptr.is_null() {
        return 0;
    }
    let vm = unsafe { &*vm_ptr };
    match vm.check_execution_cancelled() {
        Ok(()) => 0,
        Err(error) => vm_runtime_error_to_halt(vm, error),
    }
}

pub(crate) fn active_execution_cancelled() -> bool {
    let vm_ptr = get_jit_vm_ptr();
    !vm_ptr.is_null() && unsafe { &*vm_ptr }.is_cancellation_requested()
}

/// Property helpers represent interpreter `VmError` unwinding with the JIT's
/// halt sentinel. Record the failure first so the compiled-frame boundary can
/// surface the same immediate error instead of treating it as an ordinary
/// Result value and continuing execution.
fn vm_runtime_error_to_halt(vm: &VirtualMachine, err: VmError) -> i64 {
    // Result propagation has already recorded its original payload. Do not
    // overwrite that state with the display-formatted VmError (which prefixes
    // `Runtime error:` and caused successively wrapped JIT diagnostics).
    if !vm.has_failed() && !vm.has_cancelled() {
        let message = match &err {
            VmError::RuntimeError(error) => error.message.clone(),
            _ => err.to_string(),
        };
        // Marked plain so the boundary re-raises the message exactly as the
        // interpreter would, without the Result-consumption prefix.
        vm.set_failure_plain_vm_error(message.clone(), Val::from(message));
    }
    HALT_SENTINEL
}

/// HOT_OWNED_TRACE=1 logs every OwnedVal handle event with the caller's
/// return address — the tool that pinpointed the flow-result ownership
/// theft. Cached: env lookup is far too expensive per handle event.
#[inline(always)]
fn owned_trace_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("HOT_OWNED_TRACE").is_ok())
}

/// Best-effort caller return address via the frame pointer. Diagnostic
/// only (HOT_OWNED_TRACE); on both supported arches the saved return
/// address sits one word above the frame pointer. Other arches get 0.
#[inline(always)]
fn owned_trace_caller() -> u64 {
    #[cfg(target_arch = "aarch64")]
    unsafe {
        let fp: *const u64;
        std::arch::asm!("mov {}, x29", out(reg) fp);
        *fp.add(1)
    }
    #[cfg(target_arch = "x86_64")]
    unsafe {
        let fp: *const u64;
        std::arch::asm!("mov {}, rbp", out(reg) fp);
        *fp.add(1)
    }
    #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
    {
        0
    }
}

fn new_owned_val(val: Val) -> i64 {
    let r = Arc::into_raw(Arc::new(val)) as i64;
    if owned_trace_enabled() {
        eprintln!("NEW {r:#x} from {:#x}", owned_trace_caller());
    }
    r
}

/// What the `take` argument of the access helpers says to take the part for
/// (`moves::flag::PART`, `moves::flag::FIELD`).
const TAKE_PART: i64 = 1;
const TAKE_FIELD: i64 = 2;

/// Take the part at `key` out of the object behind the handle `object`, when
/// `take` is nonzero and nothing else holds the object
/// (`vm::take_part_of`, `vm::take_field_of`). Gives a handle to the part.
///
/// # Safety
/// Both are live handles, and the code owns `object` if `take` is nonzero.
unsafe fn take_part_of_handle(object: i64, key: i64, take: i64) -> Option<i64> {
    if take == 0 || object == 0 {
        return None;
    }
    // Borrowed: the register keeps its handle.
    let mut object = mem::ManuallyDrop::new(unsafe { Arc::from_raw(object as *const Val) });
    let key = unsafe { &*(key as *const Val) };
    let object = Arc::get_mut(&mut object)?;
    let part = if take == TAKE_FIELD {
        crate::lang::runtime::vm::take_field_of(object, key).map(|(part, _)| part)
    } else {
        crate::lang::runtime::vm::take_part_of(object, key)
    };
    part.map(new_owned_val)
}

unsafe fn take_owned_val(raw: i64) -> Val {
    if owned_trace_enabled() {
        eprintln!("TAKE {raw:#x} from {:#x}", owned_trace_caller());
    }
    if raw == 0 {
        return Val::Null;
    }
    // The last handle gives its value up as it is, so a collection it holds
    // stays held by one value only.
    Arc::unwrap_or_clone(unsafe { Arc::from_raw(raw as *const Val) })
}

unsafe fn decode_helper_val(kind: i64, raw: i64) -> Val {
    match kind {
        HELPER_VAL_KIND_INT => Val::Int(raw),
        HELPER_VAL_KIND_BOOL => Val::Bool(raw != 0),
        HELPER_VAL_KIND_DEC => Val::Dec(unsafe { *(raw as *const D256) }),
        HELPER_VAL_KIND_NULL => Val::Null,
        HELPER_VAL_KIND_OWNED if raw != 0 => {
            let ptr = raw as *const Val;
            unsafe { Arc::increment_strong_count(ptr) };
            let arc = unsafe { Arc::from_raw(ptr) };
            (*arc).clone()
        }
        HELPER_VAL_KIND_OWNED => Val::Null,
        HELPER_VAL_KIND_OWNED_TAKE => unsafe { take_owned_val(raw) },
        HELPER_VAL_KIND_TYPE_TOKEN => type_token_name(raw).map_or(Val::Null, Val::from),
        _ => Val::Null,
    }
}

fn helper_value_kind(kind: RawKind) -> i64 {
    match kind {
        RawKind::Int => HELPER_VAL_KIND_INT,
        RawKind::Bool => HELPER_VAL_KIND_BOOL,
        RawKind::Dec => HELPER_VAL_KIND_DEC,
        RawKind::Null => HELPER_VAL_KIND_NULL,
        RawKind::OwnedVal => HELPER_VAL_KIND_OWNED,
        RawKind::TypeTag | RawKind::StringConst => HELPER_VAL_KIND_TYPE_TOKEN,
    }
}

/// Normalize a register's kind+value for passing to trampolines.
///
/// Every `RawKind` (including `TypeTag` and `StringConst`, which encode as
/// `HELPER_VAL_KIND_TYPE_TOKEN` and are decoded from their runtime token in
/// [`decode_helper_val`]) passes through directly.
fn normalize_for_trampoline(
    _builder: &mut FunctionBuilder<'_>,
    kind: RawKind,
    raw: cranelift_codegen::ir::Value,
) -> (RawKind, cranelift_codegen::ir::Value) {
    (kind, raw)
}

/// Resolve a register's kind+value for passing to a VM trampoline.
///
/// `TypeTag` and `StringConst` carry a runtime type token (`TYPE_TOKEN_*`) and
/// are tagged with `HELPER_VAL_KIND_TYPE_TOKEN` by [`helper_value_kind`], so
/// [`decode_helper_val`] reconstructs the exact type-path string from the
/// register's live value even across branches, moves, and register reuse.
fn resolve_trampoline_arg(
    _program: &BytecodeProgram,
    _instructions: &[Instruction],
    _reg: u32,
    kind: RawKind,
    raw: cranelift_codegen::ir::Value,
    builder: &mut FunctionBuilder<'_>,
) -> (RawKind, cranelift_codegen::ir::Value) {
    normalize_for_trampoline(builder, kind, raw)
}

fn clone_owned_raw(
    builder: &mut FunctionBuilder<'_>,
    helper_refs: &JitHelperRefs,
    raw: cranelift_codegen::ir::Value,
) -> cranelift_codegen::ir::Value {
    let call = builder.ins().call(helper_refs.clone_owned_val, &[raw]);
    builder.inst_results(call)[0]
}

fn drop_owned_var(builder: &mut FunctionBuilder<'_>, helper_refs: &JitHelperRefs, var: Place) {
    let raw = var.get(builder);
    builder.ins().call(helper_refs.drop_owned_val, &[raw]);
}

fn drop_owned_raw(
    builder: &mut FunctionBuilder<'_>,
    helper_refs: &JitHelperRefs,
    raw: cranelift_codegen::ir::Value,
) {
    builder.ins().call(helper_refs.drop_owned_val, &[raw]);
}

/// The start of a collecting flow's accumulator: an owned reference to an
/// empty collection, for `All<Map>` or `All<Vec>`. The empty collection is
/// made once, at compile time; each run takes its own reference to it, since
/// the flow's result owns what the accumulator holds at its end. Handing out
/// the shared collection itself let a caller free it while the compiled code
/// still used it.
fn emit_empty_accumulator(
    builder: &mut FunctionBuilder<'_>,
    helper_refs: &JitHelperRefs,
    modifier: FlowResultModifier,
) -> cranelift_codegen::ir::Value {
    let empty = match modifier {
        FlowResultModifier::Map => baked_owned_val(Val::map(ValIndexMap::default())),
        FlowResultModifier::Vec => baked_owned_val(Val::vec(Vec::new())),
        FlowResultModifier::One => {
            unreachable!("flow accumulator only created for Map/Vec modifiers")
        }
    };
    let empty = builder.ins().iconst(types::I64, empty);
    clone_owned_raw(builder, helper_refs, empty)
}

/// Add `item`, an owned value, to a collecting flow's accumulator: appended
/// for `All<Vec>`, under `key` for `All<Map>`. The helpers take the
/// accumulator, give back its replacement, and borrow `item`, which this
/// releases.
fn emit_accumulate(
    builder: &mut FunctionBuilder<'_>,
    helper_refs: &JitHelperRefs,
    acc_var: Place,
    modifier: FlowResultModifier,
    key: impl FnOnce() -> Result<String, String>,
    item: cranelift_codegen::ir::Value,
) -> Result<(), String> {
    let acc = acc_var.get(builder);
    let call = match modifier {
        FlowResultModifier::Map => {
            let key = baked_owned_val(Val::Str(key()?.into()));
            let key = builder.ins().iconst(types::I64, key);
            builder
                .ins()
                .call(helper_refs.set_element, &[acc, key, item])
        }
        FlowResultModifier::Vec => builder.ins().call(helper_refs.vec_push, &[acc, item]),
        FlowResultModifier::One => {
            unreachable!("flow accumulator only created for Map/Vec modifiers")
        }
    };
    let new_acc = builder.inst_results(call)[0];
    drop_owned_raw(builder, helper_refs, item);
    acc_var.set(builder, new_acc);
    Ok(())
}

fn collect_used_registers(instructions: &[Instruction]) -> std::collections::BTreeSet<u32> {
    let mut regs = std::collections::BTreeSet::new();
    for inst in instructions {
        match inst {
            Instruction::LoadConst { dest, .. } => {
                regs.insert(*dest);
            }
            Instruction::LoadVar { dest, .. } => {
                regs.insert(*dest);
            }
            Instruction::StoreVar { value, .. } => {
                regs.insert(*value);
            }
            Instruction::Move { dest, src } => {
                regs.insert(*dest);
                regs.insert(*src);
            }
            Instruction::Add { dest, left, right }
            | Instruction::Sub { dest, left, right }
            | Instruction::Mul { dest, left, right } => {
                regs.insert(*dest);
                regs.insert(*left);
                regs.insert(*right);
            }
            Instruction::Eq { dest, left, right } => {
                regs.insert(*dest);
                regs.insert(*left);
                regs.insert(*right);
            }
            Instruction::GetTypePath { dest, value } => {
                regs.insert(*dest);
                regs.insert(*value);
            }
            Instruction::IsType { dest, value, .. } => {
                regs.insert(*dest);
                regs.insert(*value);
            }
            Instruction::StrEndsWith {
                dest,
                string,
                suffix,
            } => {
                regs.insert(*dest);
                regs.insert(*string);
                regs.insert(*suffix);
            }
            Instruction::LoadFunctionRef { dest, .. } => {
                regs.insert(*dest);
            }
            Instruction::JumpIf { condition, .. } | Instruction::JumpIfNot { condition, .. } => {
                regs.insert(*condition);
            }
            Instruction::CondBranchStart { condition, .. } => {
                regs.insert(*condition);
            }
            Instruction::CondBranchEnd { result, .. } => {
                regs.insert(*result);
            }
            Instruction::EndFlow { dest } => {
                regs.insert(*dest);
            }
            Instruction::Call {
                dest,
                function,
                args_start,
                args_count,
            } => {
                regs.insert(*dest);
                regs.insert(*function);
                for i in 0..(*args_count as u32) {
                    regs.insert(*args_start + i);
                }
            }
            Instruction::CallUserFunction {
                dest,
                args_start,
                args_count,
                ..
            } => {
                regs.insert(*dest);
                for i in 0..(*args_count as u32) {
                    regs.insert(*args_start + i);
                }
            }
            Instruction::TailCall {
                args_start,
                args_count,
                ..
            } => {
                for i in 0..(*args_count as u32) {
                    regs.insert(*args_start + i);
                }
            }
            Instruction::Return { value } => {
                regs.insert(*value);
            }
            Instruction::ReturnIfErr { src } => {
                regs.insert(*src);
            }
            Instruction::MakeVec {
                dest,
                elements_start,
                count,
            } => {
                regs.insert(*dest);
                for i in 0..(*count as u32) {
                    regs.insert(*elements_start + i);
                }
            }
            Instruction::MakeMap {
                dest,
                entries_start,
                count,
            } => {
                regs.insert(*dest);
                for i in 0..(2 * *count as u32) {
                    regs.insert(*entries_start + i);
                }
            }
            Instruction::CallLibBuiltin {
                dest,
                function,
                args,
            } => {
                regs.insert(*dest);
                regs.insert(*function);
                regs.insert(*args);
            }
            Instruction::DotAccess {
                dest,
                object,
                property: _,
            } => {
                regs.insert(*dest);
                regs.insert(*object);
            }
            Instruction::MergeMaps { dest, source } => {
                regs.insert(*dest);
                regs.insert(*source);
            }
            Instruction::TemplateInterpolate {
                dest,
                parts_start,
                parts_count,
            } => {
                regs.insert(*dest);
                for i in 0..(*parts_count as u32) {
                    regs.insert(*parts_start + i);
                }
            }
            Instruction::ExtractInnerVal { dest, src } => {
                regs.insert(*dest);
                regs.insert(*src);
            }
            Instruction::EnsureResult { dest, value }
            | Instruction::ConsumeResult { dest, value } => {
                regs.insert(*dest);
                regs.insert(*value);
            }
            Instruction::SetElement {
                collection,
                index,
                value,
            } => {
                regs.insert(*collection);
                regs.insert(*index);
                regs.insert(*value);
            }
            Instruction::ConstructTyped { dest, src, .. }
            | Instruction::CheckConstraint { dest, src, .. } => {
                regs.insert(*dest);
                regs.insert(*src);
            }
            Instruction::LoadVarOrDefault { dest, .. } => {
                regs.insert(*dest);
            }
            Instruction::LoadTypeRef { dest, .. } => {
                regs.insert(*dest);
            }
            Instruction::Gt { dest, left, right } | Instruction::Lt { dest, left, right } => {
                regs.insert(*dest);
                regs.insert(*left);
                regs.insert(*right);
            }
            Instruction::DotAccessOrDefault { dest, object, .. } => {
                regs.insert(*dest);
                regs.insert(*object);
            }
            Instruction::VecAppend { vec, value } => {
                regs.insert(*vec);
                regs.insert(*value);
            }
            Instruction::CallLambda {
                dest,
                lambda,
                args_start,
                args_count,
            } => {
                regs.insert(*dest);
                regs.insert(*lambda);
                for i in 0..(*args_count as u32) {
                    regs.insert(*args_start + i);
                }
            }
            Instruction::Pipe { dest, src } => {
                regs.insert(*dest);
                regs.insert(*src);
            }
            Instruction::WrapOk { dest, src } => {
                regs.insert(*dest);
                regs.insert(*src);
            }
            Instruction::DeferredVarExpr { thunk, .. } => {
                regs.insert(*thunk);
            }
            Instruction::CallWithSpread {
                dest,
                function,
                args_start,
                args_count,
                ..
            } => {
                regs.insert(*dest);
                regs.insert(*function);
                for i in 0..(*args_count as u32) {
                    regs.insert(*args_start + i);
                }
            }
            Instruction::DynamicDotAccess {
                dest,
                object,
                property,
            } => {
                regs.insert(*dest);
                regs.insert(*object);
                regs.insert(*property);
            }
            Instruction::DynamicDotSet {
                object,
                property,
                value,
                ..
            } => {
                regs.insert(*object);
                regs.insert(*property);
                regs.insert(*value);
            }
            Instruction::DotSet { object, value, .. } => {
                regs.insert(*object);
                regs.insert(*value);
            }
            Instruction::MakeVecWithSpread {
                dest,
                elements_start,
                count,
                ..
            } => {
                regs.insert(*dest);
                for i in 0..(*count as u32) {
                    regs.insert(*elements_start + i);
                }
            }
            Instruction::StoreGlobal { value, .. } => {
                regs.insert(*value);
            }
            Instruction::StrStartsWith {
                dest,
                string,
                prefix,
            } => {
                regs.insert(*dest);
                regs.insert(*string);
                regs.insert(*prefix);
            }
            Instruction::CallNative {
                dest,
                args_start,
                args_count,
                ..
            } => {
                regs.insert(*dest);
                for i in 0..(*args_count as u32) {
                    regs.insert(*args_start + i);
                }
            }
            Instruction::DefineFunction { dest, .. } => {
                regs.insert(*dest);
            }
            Instruction::LoadScoped { dest, .. } => {
                regs.insert(*dest);
            }
            Instruction::CaptureVar { dest, .. } => {
                regs.insert(*dest);
            }
            // Instructions not listed above either have no register operands
            // (EnterScope, ExitScope, BeginErrorCapture, EndErrorCapture,
            // SetNamespace, BeginFlow) or are VM-only (LoadGlobal, StoreScoped,
            // VecPush) and will bail out before register mapping is consulted.
            _ => {}
        }
    }
    regs
}

/// The predictions to compile a body against, best first. The forward
/// prescan can't type a branch that ends in a self-call, so a self-recursive
/// body that comes back owned tries each raw kind: one the prescan
/// reproduces, with self-calls assumed to return it, is a consistent guess.
/// The conservative prediction follows, and last the one in which every
/// result is boxed.
fn predict_return_kinds(
    instructions: &[Instruction],
    program: &BytecodeProgram,
    function_id: FunctionId,
    signature: &TypeSig,
    param_names: &[String],
    scope: CallScope<'_>,
) -> Vec<ReturnPrediction> {
    let conservative = prescan_return_kind(
        instructions,
        program,
        function_id,
        signature,
        param_names,
        None,
    );
    let calls_itself = body_calls_function(program, function_id, instructions, scope);
    let mut predictions = Vec::with_capacity(3);
    if calls_itself && matches!(conservative, None | Some(JitValueKind::OwnedVal)) {
        let raw = [
            (RawKind::Int, JitValueKind::Int),
            (RawKind::Dec, JitValueKind::Dec),
            (RawKind::Bool, JitValueKind::Bool),
        ];
        if let Some((_, kind)) = raw.into_iter().find(|&(assumed, kind)| {
            prescan_return_kind(
                instructions,
                program,
                function_id,
                signature,
                param_names,
                Some(assumed),
            ) == Some(kind)
        }) {
            predictions.push(ReturnPrediction::raw(Some(kind)));
        }
        // Self-calls read an owned result, so the body gives one.
        predictions.push(ReturnPrediction {
            kind: Some(JitValueKind::OwnedVal),
            box_returns: true,
            box_flows: false,
        });
    } else {
        predictions.push(ReturnPrediction::raw(conservative));
    }
    predictions.push(ReturnPrediction::BOXED);
    predictions
}

/// Work out the kind of the values a body returns, without generating code,
/// by tracking register kinds through its instructions. `None` when it can't
/// be told.
/// `assumed_self_kind` is what a self-call returns before any `Return` has
/// typed the body.
fn prescan_return_kind(
    instructions: &[Instruction],
    program: &BytecodeProgram,
    function_id: FunctionId,
    signature: &TypeSig,
    param_names: &[String],
    assumed_self_kind: Option<RawKind>,
) -> Option<JitValueKind> {
    let mut reg_kinds: AHashMap<u32, RawKind> = AHashMap::new();
    let mut var_kinds: AHashMap<u32, RawKind> = AHashMap::new();
    let mut prescan_thunks: AHashMap<u32, crate::lang::bytecode::LambdaInfo> = AHashMap::new();

    // Map param names (as constant indices) to their signature kinds
    let mut param_kind_by_name: AHashMap<String, RawKind> = AHashMap::new();
    for (idx, name) in param_names.iter().enumerate() {
        if let Some(tag) = signature.args.get(idx)
            && let Some(kind) = tag.raw_kind()
        {
            param_kind_by_name.insert(name.clone(), kind);
        }
    }

    fn resolve_var_name(program: &BytecodeProgram, var_name: u32) -> Option<&str> {
        match program.constants.get(var_name as usize)? {
            Constant::Val(Val::Str(s)) => Some(s),
            Constant::StringRef(s) => Some(s),
            _ => None,
        }
    }

    let mut return_kind: Option<JitValueKind> = None;
    let assumed_self_jvk = match assumed_self_kind {
        Some(RawKind::Int) => Some(JitValueKind::Int),
        Some(RawKind::Dec) => Some(JitValueKind::Dec),
        Some(RawKind::Bool) => Some(JitValueKind::Bool),
        _ => None,
    };
    // Each open flow: whether it accumulates (Map/Vec), the kinds its
    // branches produce, and whether it can end with no branch taken (it has
    // no default arm), which makes its result Null.
    let mut flows: Vec<(bool, Vec<Option<RawKind>>, bool)> = Vec::new();

    for (inst_ip, inst) in instructions.iter().enumerate() {
        match inst {
            Instruction::BeginFlow {
                result_modifier, ..
            } => {
                let can_end_unmatched =
                    find_matching_end_flow(instructions, inst_ip).is_ok_and(|end_ip| {
                        flow_can_end_unmatched(instructions, program, inst_ip, end_ip)
                    });
                flows.push((
                    matches!(
                        result_modifier,
                        FlowResultModifier::Map | FlowResultModifier::Vec
                    ),
                    Vec::new(),
                    can_end_unmatched,
                ));
            }
            Instruction::CondBranchEnd { result, .. } => {
                if let Some((_, kinds, _)) = flows.last_mut() {
                    kinds.push(reg_kinds.get(result).copied());
                }
            }
            Instruction::LoadConst { dest, constant } => {
                let kind = match program.constants.get(*constant as usize) {
                    Some(Constant::Val(Val::Int(_))) => Some(RawKind::Int),
                    Some(Constant::Val(Val::Bool(_))) => Some(RawKind::Bool),
                    Some(Constant::Val(Val::Null)) => Some(RawKind::Null),
                    Some(Constant::Val(Val::Dec(_))) => Some(RawKind::Dec),
                    Some(Constant::Val(Val::Str(_)))
                    | Some(Constant::StringRef(_))
                    | Some(Constant::FunctionRef(_)) => Some(RawKind::OwnedVal),
                    Some(Constant::Val(Val::Box(b))) => {
                        if let Some(lambda) = b
                            .as_any()
                            .downcast_ref::<crate::lang::bytecode::LambdaInfo>()
                            && lambda.overloads.is_none()
                        {
                            prescan_thunks.insert(*dest, lambda.clone());
                        }
                        Some(RawKind::OwnedVal)
                    }
                    _ => None,
                };
                if let Some(k) = kind {
                    reg_kinds.insert(*dest, k);
                }
            }
            Instruction::LoadVar { dest, var_name } => {
                if let Some(k) = var_kinds.get(var_name).copied() {
                    reg_kinds.insert(*dest, k);
                } else if let Some(name) = resolve_var_name(program, *var_name)
                    && let Some(k) = param_kind_by_name.get(name).copied()
                {
                    reg_kinds.insert(*dest, k);
                }
            }
            Instruction::StoreVar { var_name, value } => {
                if let Some(k) = reg_kinds.get(value).copied() {
                    var_kinds.insert(*var_name, k);
                }
            }
            Instruction::Move { dest, src } => {
                if let Some(thunk) = prescan_thunks.get(src).cloned() {
                    prescan_thunks.insert(*dest, thunk);
                }
                if let Some(k) = reg_kinds.get(src).copied() {
                    reg_kinds.insert(*dest, k);
                }
            }
            Instruction::ConsumeResult { dest, value } => {
                if let Some(k) = reg_kinds.get(value).copied() {
                    reg_kinds.insert(*dest, k);
                }
            }
            Instruction::Add { dest, left, right }
            | Instruction::Sub { dest, left, right }
            | Instruction::Mul { dest, left, right } => {
                let kind = arithmetic_result_kind(
                    reg_kinds.get(left).copied(),
                    reg_kinds.get(right).copied(),
                )
                .unwrap_or(RawKind::OwnedVal);
                reg_kinds.insert(*dest, kind);
            }
            Instruction::Eq { dest, .. }
            | Instruction::Lt { dest, .. }
            | Instruction::Gt { dest, .. }
            | Instruction::IsType { dest, .. } => {
                reg_kinds.insert(*dest, RawKind::Bool);
            }
            Instruction::CallUserFunction {
                dest,
                function_id: fid,
                args_start,
                args_count,
            } => {
                if *fid == function_id {
                    if let Some(k) = return_kind.map(|k| k.raw_kind()).or(assumed_self_kind) {
                        reg_kinds.insert(*dest, k);
                    }
                } else {
                    // Check if this is a call with thunk args that we can analyze
                    let callee = program.functions.get(*fid as usize);
                    let has_lazy = callee.is_some_and(|f| f.lazy_params.iter().any(|&lp| lp));
                    if has_lazy {
                        let count = usize::from(*args_count);
                        // Phase 1: resolve thunks that don't depend on self-recursive return kind
                        let mut inferred_kind: Option<RawKind> = None;
                        for i in 0..count {
                            let arg_reg = *args_start + i as u32;
                            if let Some(lambda) = prescan_thunks.get(&arg_reg)
                                && let Some(k) = prescan_thunk_return_kind(
                                    &lambda.instructions,
                                    program,
                                    function_id,
                                    signature,
                                    param_names,
                                    return_kind.or(assumed_self_jvk),
                                )
                            {
                                inferred_kind = Some(k);
                                break;
                            }
                        }
                        // Phase 2: if we got a kind, use it as provisional return_kind
                        // and re-check unresolved thunks
                        if let Some(k) = inferred_kind {
                            let provisional = match k {
                                RawKind::Int => Some(JitValueKind::Int),
                                RawKind::Bool => Some(JitValueKind::Bool),
                                RawKind::Dec => Some(JitValueKind::Dec),
                                RawKind::Null => Some(JitValueKind::Null),
                                RawKind::OwnedVal => Some(JitValueKind::OwnedVal),
                                RawKind::TypeTag | RawKind::StringConst => None,
                            };
                            let mut consistent = true;
                            for i in 0..count {
                                let arg_reg = *args_start + i as u32;
                                if let Some(lambda) = prescan_thunks.get(&arg_reg)
                                    && let Some(k2) = prescan_thunk_return_kind(
                                        &lambda.instructions,
                                        program,
                                        function_id,
                                        signature,
                                        param_names,
                                        return_kind.or(assumed_self_jvk).or(provisional),
                                    )
                                    && k2 != k
                                {
                                    consistent = false;
                                }
                            }
                            if consistent {
                                reg_kinds.insert(*dest, k);
                            } else {
                                reg_kinds.insert(*dest, RawKind::OwnedVal);
                            }
                        } else {
                            reg_kinds.insert(*dest, RawKind::OwnedVal);
                        }
                    } else {
                        // A call the emitter lowers to an intrinsic.
                        let name = callee.map(|f| f.name.as_str());
                        let kind = intrinsic_call_kind(name, *args_start, *args_count, &reg_kinds);
                        reg_kinds.insert(*dest, kind.unwrap_or(RawKind::OwnedVal));
                    }
                }
            }
            Instruction::Call {
                dest,
                function: fn_reg,
                args_start,
                args_count,
            } => {
                let fn_name = resolve_const_function_name(instructions, program, inst_ip, *fn_reg);
                let callee_idx = fn_name
                    .as_ref()
                    .filter(|n| n.starts_with("::"))
                    .and_then(|name| find_function_exact(program, name, Some(*args_count)));
                let callee = callee_idx.and_then(|idx| program.functions.get(idx));
                let has_lazy = callee.is_some_and(|f| f.lazy_params.iter().any(|&lp| lp));
                if has_lazy {
                    let count = usize::from(*args_count);
                    let mut inferred_kind: Option<RawKind> = None;
                    for i in 0..count {
                        let arg_reg = *args_start + i as u32;
                        if let Some(lambda) = prescan_thunks.get(&arg_reg)
                            && let Some(k) = prescan_thunk_return_kind(
                                &lambda.instructions,
                                program,
                                function_id,
                                signature,
                                param_names,
                                return_kind.or(assumed_self_jvk),
                            )
                        {
                            inferred_kind = Some(k);
                            break;
                        }
                    }
                    if let Some(k) = inferred_kind {
                        let provisional = match k {
                            RawKind::Int => Some(JitValueKind::Int),
                            RawKind::Bool => Some(JitValueKind::Bool),
                            RawKind::Dec => Some(JitValueKind::Dec),
                            RawKind::Null => Some(JitValueKind::Null),
                            RawKind::OwnedVal => Some(JitValueKind::OwnedVal),
                            RawKind::TypeTag | RawKind::StringConst => None,
                        };
                        let mut consistent = true;
                        for i in 0..count {
                            let arg_reg = *args_start + i as u32;
                            if let Some(lambda) = prescan_thunks.get(&arg_reg)
                                && let Some(k2) = prescan_thunk_return_kind(
                                    &lambda.instructions,
                                    program,
                                    function_id,
                                    signature,
                                    param_names,
                                    return_kind.or(assumed_self_jvk).or(provisional),
                                )
                                && k2 != k
                            {
                                consistent = false;
                            }
                        }
                        if consistent {
                            reg_kinds.insert(*dest, k);
                        } else {
                            reg_kinds.insert(*dest, RawKind::OwnedVal);
                        }
                    } else {
                        reg_kinds.insert(*dest, RawKind::OwnedVal);
                    }
                } else if callee_idx == Some(function_id as usize) {
                    // This function, called by name.
                    if let Some(k) = return_kind.map(|k| k.raw_kind()).or(assumed_self_kind) {
                        reg_kinds.insert(*dest, k);
                    }
                } else {
                    // A call the emitter lowers to an intrinsic, unless the
                    // name is a parameter holding a function.
                    let through_param = fn_name.as_deref().is_some_and(|n| {
                        !n.starts_with("::") && param_names.iter().any(|p| p == n)
                    });
                    let kind = if through_param {
                        None
                    } else {
                        intrinsic_call_kind(
                            fn_name.as_deref(),
                            *args_start,
                            *args_count,
                            &reg_kinds,
                        )
                    };
                    reg_kinds.insert(*dest, kind.unwrap_or(RawKind::OwnedVal));
                }
            }
            Instruction::MakeVec { dest, .. }
            | Instruction::MakeMap { dest, .. }
            | Instruction::CallLibBuiltin { dest, .. }
            | Instruction::DotAccess { dest, .. }
            | Instruction::TemplateInterpolate { dest, .. }
            | Instruction::DynamicDotAccess { dest, .. }
            | Instruction::MakeVecWithSpread { dest, .. }
            | Instruction::CallNative { dest, .. }
            | Instruction::DefineFunction { dest, .. }
            | Instruction::LoadScoped { dest, .. }
            | Instruction::CaptureVar { dest, .. } => {
                reg_kinds.insert(*dest, RawKind::OwnedVal);
            }
            Instruction::StrStartsWith { dest, .. } => {
                reg_kinds.insert(*dest, RawKind::Bool);
            }
            Instruction::MergeMaps { dest, .. } => {
                reg_kinds.insert(*dest, RawKind::OwnedVal);
            }
            // A check the emitter fuses with its `ReturnIfErr` keeps a raw
            // value's kind (see `CheckConstraint` in `emit_instruction`).
            Instruction::CheckConstraint {
                dest,
                src,
                spec,
                test,
            } => {
                let fused_kind = reg_kinds.get(src).copied().filter(|&kind| {
                    !*test
                        && matches!(kind, RawKind::Int | RawKind::Dec | RawKind::Bool)
                        && matches!(
                            instructions.get(inst_ip + 1),
                            Some(
                                Instruction::ReturnIfErr { src: checked }
                                    | Instruction::Return { value: checked }
                            ) if checked == dest
                        )
                        && matches!(
                            program.constants.get(*spec as usize),
                            Some(Constant::Val(spec_val)) if get_val(spec_val, "type")
                                .is_some_and(|node| spec_keeps_raw_kind(program, node, kind, 0))
                        )
                });
                reg_kinds.insert(*dest, fused_kind.unwrap_or(RawKind::OwnedVal));
            }
            // A flow's branches define its result, not the default loaded
            // into the register before them: reading that `Null` made a
            // self-call's result `Null`.
            Instruction::EndFlow { dest } => {
                let kind = match flows.pop() {
                    Some((true, _, _)) => Some(RawKind::OwnedVal),
                    Some((false, kinds, can_end_unmatched)) if !kinds.is_empty() => {
                        Some(match kinds[0] {
                            // The unmatched path's Null is a kind of its own
                            // beside the branches' (see
                            // `ScannedFlow::needs_owned`).
                            Some(first) if can_end_unmatched && first != RawKind::Null => {
                                RawKind::OwnedVal
                            }
                            Some(first) if kinds.iter().all(|kind| *kind == Some(first)) => first,
                            _ => RawKind::OwnedVal,
                        })
                    }
                    _ => None,
                };
                match kind {
                    Some(kind) => {
                        reg_kinds.insert(*dest, kind);
                    }
                    None => {
                        reg_kinds.entry(*dest).or_insert(RawKind::OwnedVal);
                    }
                }
            }
            Instruction::Return { value } => {
                let kind = reg_kinds.get(value).copied()?;
                let jvk = match kind {
                    RawKind::Int => JitValueKind::Int,
                    RawKind::Bool => JitValueKind::Bool,
                    RawKind::Dec => JitValueKind::Dec,
                    RawKind::Null => JitValueKind::Null,
                    RawKind::OwnedVal => JitValueKind::OwnedVal,
                    RawKind::TypeTag | RawKind::StringConst => return None,
                };
                if let Some(existing) = return_kind {
                    if existing != jvk {
                        return None;
                    }
                } else {
                    return_kind = Some(jvk);
                }
            }
            // Instructions not listed above don't produce register results that affect
            // return-kind inference. This includes control flow (Jump, JumpIf, JumpIfNot,
            // BeginFlow, EndFlow, CondBranch*, Pipe), scope management (EnterScope,
            // ExitScope, StoreVar), error handling (ReturnIfErr, BeginErrorCapture,
            // EndErrorCapture, WrapOk), and instructions not yet JIT-compiled.
            _ => {}
        }
    }

    return_kind
}

/// Determine the return kind of a thunk's instructions during prescan.
fn prescan_thunk_return_kind(
    instructions: &[Instruction],
    program: &BytecodeProgram,
    parent_function_id: FunctionId,
    parent_signature: &TypeSig,
    parent_param_names: &[String],
    parent_return_kind: Option<JitValueKind>,
) -> Option<RawKind> {
    let mut reg_kinds: AHashMap<u32, RawKind> = AHashMap::new();

    let mut param_kind_by_name: AHashMap<String, RawKind> = AHashMap::new();
    for (idx, name) in parent_param_names.iter().enumerate() {
        if let Some(tag) = parent_signature.args.get(idx)
            && let Some(k) = tag.raw_kind()
        {
            param_kind_by_name.insert(name.clone(), k);
        }
    }

    let mut thunk_return_kind: Option<RawKind> = None;

    for (inst_ip, inst) in instructions.iter().enumerate() {
        match inst {
            Instruction::LoadConst { dest, constant } => {
                let kind = match program.constants.get(*constant as usize) {
                    Some(Constant::Val(Val::Int(_))) => Some(RawKind::Int),
                    Some(Constant::Val(Val::Bool(_))) => Some(RawKind::Bool),
                    Some(Constant::Val(Val::Null)) => Some(RawKind::Null),
                    Some(Constant::Val(Val::Dec(_))) => Some(RawKind::Dec),
                    _ => Some(RawKind::OwnedVal),
                };
                if let Some(k) = kind {
                    reg_kinds.insert(*dest, k);
                }
            }
            Instruction::LoadVar { dest, var_name } => {
                if let Some(name) =
                    program
                        .constants
                        .get(*var_name as usize)
                        .and_then(|c| match c {
                            Constant::Val(Val::Str(s)) => Some(&**s),
                            Constant::StringRef(s) | Constant::FunctionRef(s) => Some(&**s),
                            _ => None,
                        })
                    && let Some(k) = param_kind_by_name.get(name).copied()
                {
                    reg_kinds.insert(*dest, k);
                }
            }
            Instruction::Move { dest, src } | Instruction::ConsumeResult { dest, value: src } => {
                if let Some(k) = reg_kinds.get(src).copied() {
                    reg_kinds.insert(*dest, k);
                }
            }
            Instruction::Add { dest, left, right }
            | Instruction::Sub { dest, left, right }
            | Instruction::Mul { dest, left, right } => {
                let kind = arithmetic_result_kind(
                    reg_kinds.get(left).copied(),
                    reg_kinds.get(right).copied(),
                )
                .unwrap_or(RawKind::OwnedVal);
                reg_kinds.insert(*dest, kind);
            }
            Instruction::Lt { dest, .. } | Instruction::Gt { dest, .. } => {
                reg_kinds.insert(*dest, RawKind::Bool);
            }
            Instruction::CallUserFunction {
                dest,
                function_id: fid,
                args_start,
                args_count,
            } => {
                if *fid == parent_function_id {
                    if let Some(k) = parent_return_kind {
                        reg_kinds.insert(*dest, k.raw_kind());
                    }
                } else {
                    let name = program
                        .functions
                        .get(*fid as usize)
                        .map(|f| f.name.as_str());
                    let kind = intrinsic_call_kind(name, *args_start, *args_count, &reg_kinds);
                    reg_kinds.insert(*dest, kind.unwrap_or(RawKind::OwnedVal));
                }
            }
            Instruction::Call {
                dest,
                function: fn_reg,
                args_start,
                args_count,
            } => {
                let fn_name = resolve_const_function_name(instructions, program, inst_ip, *fn_reg);
                if let Some(kind) =
                    intrinsic_call_kind(fn_name.as_deref(), *args_start, *args_count, &reg_kinds)
                {
                    reg_kinds.insert(*dest, kind);
                } else {
                    // Detect self-recursive calls by name (qualified names only)
                    let resolved_fid = fn_name
                        .as_ref()
                        .filter(|n| n.starts_with("::"))
                        .and_then(|n| find_function_exact(program, n, Some(*args_count)));
                    if resolved_fid == Some(parent_function_id as usize) {
                        if let Some(k) = parent_return_kind {
                            reg_kinds.insert(*dest, k.raw_kind());
                        } else {
                            reg_kinds.insert(*dest, RawKind::OwnedVal);
                        }
                    } else {
                        reg_kinds.insert(*dest, RawKind::OwnedVal);
                    }
                }
            }
            Instruction::MakeVec { dest, .. }
            | Instruction::MakeMap { dest, .. }
            | Instruction::CallLibBuiltin { dest, .. }
            | Instruction::DotAccess { dest, .. }
            | Instruction::MergeMaps { dest, .. }
            | Instruction::TemplateInterpolate { dest, .. }
            | Instruction::DynamicDotAccess { dest, .. }
            | Instruction::MakeVecWithSpread { dest, .. }
            | Instruction::CallNative { dest, .. }
            | Instruction::DefineFunction { dest, .. }
            | Instruction::LoadScoped { dest, .. }
            | Instruction::CaptureVar { dest, .. } => {
                reg_kinds.insert(*dest, RawKind::OwnedVal);
            }
            Instruction::StrStartsWith { dest, .. } => {
                reg_kinds.insert(*dest, RawKind::Bool);
            }
            Instruction::Return { value } => {
                if let Some(k) = reg_kinds.get(value).copied() {
                    if let Some(existing) = thunk_return_kind {
                        if existing != k {
                            return None;
                        }
                    } else {
                        thunk_return_kind = Some(k);
                    }
                }
            }
            // Thunk instructions not listed above (control flow, scope, error handling)
            // don't produce register results that affect thunk return-kind inference.
            _ => {}
        }
    }

    thunk_return_kind
}

/// What a compiled call carries into the calls it makes: its depth, counted
/// as the interpreter counts calls, and the thread's stack limit, read once
/// when the VM enters compiled code rather than on every compiled call.
#[derive(Clone, Copy)]
struct CallFrame {
    depth: cranelift_codegen::ir::Value,
    stack_limit: cranelift_codegen::ir::Value,
    /// Where the code counts its calls of itself and its inline flows, when
    /// the VM counts calls.
    counter: Option<cranelift_codegen::ir::Value>,
}

impl CallFrame {
    /// Only the thread running the VM adds to its count, which others may read
    /// meanwhile: an aligned load and store are what relaxed atomic ones
    /// compile to. Cranelift's atomic instructions would also order memory.
    fn count_call(&self, builder: &mut FunctionBuilder<'_>) {
        if let Some(counter) = self.counter {
            let flags = MemFlagsData::trusted();
            let count = builder.ins().load(types::I64, flags, counter, 0);
            let count = builder.ins().iadd_imm_s(count, 1);
            builder.ins().store(flags, count, counter, 0);
        }
    }
}

/// Where a register, a binding or an accumulator of compiled code lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Place {
    /// A Cranelift variable, which the code reads wherever it is.
    Var(Variable),
    /// A word of the compiled call's stack frame.
    Stack(StackSlot),
}

// `Variable` has no `Hash` of its own.
impl Hash for Place {
    fn hash<H: Hasher>(&self, state: &mut H) {
        match self {
            Place::Var(var) => (false, var.as_u32()).hash(state),
            Place::Stack(slot) => (true, slot.as_u32()).hash(state),
        }
    }
}

impl Place {
    fn get(self, builder: &mut FunctionBuilder<'_>) -> cranelift_codegen::ir::Value {
        match self {
            Place::Var(var) => builder.use_var(var),
            Place::Stack(slot) => builder.ins().stack_load(types::I64, types::I64, slot, 0),
        }
    }

    fn set(self, builder: &mut FunctionBuilder<'_>, value: cranelift_codegen::ir::Value) {
        match self {
            Place::Var(var) => builder.def_var(var, value),
            Place::Stack(slot) => {
                builder.ins().stack_store(types::I64, value, slot, 0);
            }
        }
    }
}

/// How a compiled body keeps its values and leaves, shared with the lazy
/// arguments inlined in it.
struct Frame {
    /// `None` for most bodies: each exit releases what the code holds there
    /// itself. In one with many exits that hold a lot, that makes the code,
    /// and the time to compile it, grow with the square of the body's size
    /// (nearly every call can halt, and holds what the calls before it made),
    /// so its exits share the code that releases it.
    exits: Option<RefCell<SharedExits>>,
    /// How many values the exits release in code of their own so far.
    inline_releases: Cell<usize>,
}

/// The way out of a body whose places are all in its stack frame. Releasing a
/// place is one block that every exit holding it goes through, so an exit
/// costs only the places that no exit before it released.
struct SharedExits {
    /// Where an exit leaves the status word to return.
    status: StackSlot,
    /// Returns the status word.
    leave: ReleaseChain,
    /// Jumps back to run the body again, for a self tail call.
    repeat: ReleaseChain,
    /// The block that releases a place and goes on to another block.
    blocks: AHashMap<(cranelift_codegen::ir::Block, Place), cranelift_codegen::ir::Block>,
    /// The places that ever own a value, null when the body starts.
    owning: AHashSet<Place>,
}

/// Blocks that each release a place, leading to `end`.
struct ReleaseChain {
    end: cranelift_codegen::ir::Block,
    /// What the last exit released, in reverse. The next one keeps the order,
    /// so the two share the blocks of the places both hold.
    order: Vec<Place>,
}

impl Frame {
    /// A place for a new register or binding.
    fn place(&self, builder: &mut FunctionBuilder<'_>) -> Place {
        if self.exits.is_some() {
            Place::Stack(builder.create_sized_stack_slot(StackSlotData::new(
                StackSlotKind::ExplicitSlot,
                mem::size_of::<i64>() as u32,
                3,
            )))
        } else {
            Place::Var(builder.declare_var(types::I64))
        }
    }

    /// An exit releases `count` values in code of its own.
    fn releases_inline(&self, count: usize) {
        self.inline_releases.set(self.inline_releases.get() + count);
    }

    /// Fails once the exits release too much in code of their own.
    fn check_inline_releases(&self) -> Result<(), String> {
        if self.exits.is_none() && self.inline_releases.get() > max_inline_releases() {
            return Err(format!("{SHARE_EXITS_BAILOUT}: the exits hold too much"));
        }
        Ok(())
    }

    /// `place` is about to own a value. Code on a path that didn't come
    /// through here may release it all the same, so it starts as null. (A
    /// variable does already.)
    fn owns(&self, place: Place) {
        if let Some(exits) = &self.exits {
            exits.borrow_mut().owning.insert(place);
        }
    }
}

impl SharedExits {
    fn new(builder: &mut FunctionBuilder<'_>) -> Self {
        let chain = |end| ReleaseChain {
            end,
            order: Vec::new(),
        };
        Self {
            status: builder.create_sized_stack_slot(StackSlotData::new(
                StackSlotKind::ExplicitSlot,
                mem::size_of::<i64>() as u32,
                3,
            )),
            leave: chain(builder.create_block()),
            repeat: chain(builder.create_block()),
            blocks: AHashMap::new(),
            owning: AHashSet::new(),
        }
    }

    /// Release `held` and return `status` from the compiled function.
    fn leave(
        &mut self,
        builder: &mut FunctionBuilder<'_>,
        helper_refs: &JitHelperRefs,
        held: &[Place],
        status: cranelift_codegen::ir::Value,
    ) {
        builder
            .ins()
            .stack_store(types::I64, status, self.status, 0);
        self.leave
            .enter(&mut self.blocks, builder, helper_refs, held);
    }

    /// Release `held` and run the body again.
    fn repeat(
        &mut self,
        builder: &mut FunctionBuilder<'_>,
        helper_refs: &JitHelperRefs,
        held: &[Place],
    ) {
        self.repeat
            .enter(&mut self.blocks, builder, helper_refs, held);
    }
}

impl SharedExits {
    /// Fill the blocks the exits lead to, and make the places that own a
    /// value start as null, now that all of them are known.
    fn finish(
        &self,
        builder: &mut FunctionBuilder<'_>,
        helper_refs: &JitHelperRefs,
        start_block: cranelift_codegen::ir::Block,
        params: &[(Place, RawKind)],
        next_params: &[Place],
    ) {
        builder.switch_to_block(self.leave.end);
        let status = builder
            .ins()
            .stack_load(types::I64, types::I64, self.status, 0);
        builder.ins().return_(&[status]);

        builder.switch_to_block(self.repeat.end);
        for (&(param, kind), &next) in params.iter().zip(next_params) {
            if kind == RawKind::OwnedVal {
                drop_owned_var(builder, helper_refs, param);
            }
            let value = next.get(builder);
            param.set(builder, value);
        }
        builder.ins().jump(start_block, &[]);

        let mut cursor = FuncCursor::new(builder.func).at_first_insertion_point(start_block);
        let null = cursor.ins().iconst(types::I64, 0);
        for place in &self.owning {
            if let Place::Stack(slot) = *place {
                cursor.ins().stack_store(types::I64, null, slot, 0);
            }
        }
    }
}

impl ReleaseChain {
    /// End the current block by going through the blocks that release `held`.
    fn enter(
        &mut self,
        blocks: &mut AHashMap<(cranelift_codegen::ir::Block, Place), cranelift_codegen::ir::Block>,
        builder: &mut FunctionBuilder<'_>,
        helper_refs: &JitHelperRefs,
        held: &[Place],
    ) {
        let held_set: AHashSet<Place> = held.iter().copied().collect();
        self.order.retain(|place| held_set.contains(place));
        let known: AHashSet<Place> = self.order.iter().copied().collect();
        self.order
            .extend(held.iter().copied().filter(|place| !known.contains(place)));
        let mut new_blocks = Vec::new();
        let mut next = self.end;
        for &place in &self.order {
            let after = next;
            next = *blocks.entry((after, place)).or_insert_with(|| {
                let block = builder.create_block();
                new_blocks.push((block, place, after));
                block
            });
        }
        builder.ins().jump(next, &[]);
        for (block, place, after) in new_blocks {
            builder.switch_to_block(block);
            drop_owned_var(builder, helper_refs, place);
            builder.ins().jump(after, &[]);
        }
    }
}

/// Shared emission context for JIT instruction compilation.
/// Holds register state, locals, and program metadata so that both
/// `build_supported_body` and `compile_thunk_inline` can share instruction
/// handlers without duplicating logic.
struct EmitCtx<'a> {
    program: &'a BytecodeProgram,
    function_id: FunctionId,
    signature: &'a TypeSig,
    ptr_ty: Type,
    self_func_ref: FuncRef,
    helper_refs: JitHelperRefs,
    arg_layout: AbiLayout,
    expected_return_kind: Option<JitValueKind>,
    blocks: Vec<cranelift_codegen::ir::Block>,
    remap: AHashMap<u32, usize>,
    registers: Vec<Place>,
    register_kinds: Vec<Option<RawKind>>,
    compile_time_owned: std::collections::HashSet<usize>,
    locals: AHashMap<String, (Place, RawKind)>,
    thunk_registry: AHashMap<u32, crate::lang::bytecode::LambdaInfo>,
    /// The bindings of each enclosing scope, saved at its `EnterScope`. A
    /// binding in `locals` whose variable is also in the innermost snapshot
    /// belongs to an enclosing scope.
    scope_snapshots: Vec<AHashMap<String, (Place, RawKind)>>,
    /// The accumulators of the collecting flows open here. Each owns its
    /// collection until `EndFlow` hands it to the flow's result.
    open_accumulators: Vec<Place>,
    /// In an inlined lazy argument, what the body around it holds: a halt in
    /// the argument leaves both.
    outer_held: Vec<Place>,
    /// Where registers and bindings live, and how the code leaves.
    frame: Rc<Frame>,
    /// The body only computes (see [`only_computes`]).
    only_computes: bool,
    error_capture_active: bool,
    /// Code was emitted that reads a self-call's result as
    /// `expected_return_kind`, so the body must return that kind.
    relies_on_expected_return: bool,
    /// A function body, which may return early; an inlined thunk may not.
    function_body: bool,
    /// What returning a numeric op's result amounts to (see
    /// `numeric_err::ErrUseScope::returned`).
    returned_use: NumericErrUse,
    /// Where the body makes its calls, for resolving call names.
    call_scope: CallScope<'a>,
    /// The depth of the compiled call (its entry block's last parameter);
    /// a self-call passes one more.
    call_frame: CallFrame,
    /// The body's move plan, an entry per instruction (see
    /// [`crate::lang::moves`]), or empty for none: the values an
    /// instruction is the last to read, which the code then gives up
    /// instead of copying, as the interpreter does.
    moves: &'a [u8],
    /// The instructions `moves` is for, or empty for none.
    planned: &'a [Instruction],
    /// The registers the instruction being emitted has emptied, their handles
    /// handed on.
    emptied: Vec<usize>,
}

enum EmitResult {
    Handled,
    Unhandled,
}

impl<'a> EmitCtx<'a> {
    fn register_kind(&self, reg: u32) -> Result<RawKind, String> {
        register_kind(&self.remap, &self.register_kinds, reg)
    }

    /// The move plan's bits for the instruction at `ip`: 0 without a plan.
    fn move_flags(&self, ip: usize) -> u8 {
        self.moves.get(ip).copied().unwrap_or(0)
    }

    /// Whether the code holds `reg`'s value as its own, to give up: an
    /// `OwnedVal` handle, and not one baked into the code as a constant.
    fn owns_register(&self, reg: u32) -> bool {
        self.remap_reg(reg).is_ok_and(|idx| self.owns_index(idx))
    }

    /// [`Self::owns_register`] for the register at `idx`.
    fn owns_index(&self, idx: usize) -> bool {
        self.register_kinds[idx] == Some(RawKind::OwnedVal)
            && !self.compile_time_owned.contains(&idx)
    }

    /// The value of `reg` as a handle for a helper that takes it and returns
    /// what to define the register as. The register holds nothing meanwhile.
    fn give_operand(
        &mut self,
        builder: &mut FunctionBuilder<'_>,
        reg: u32,
    ) -> Result<cranelift_codegen::ir::Value, String> {
        let kind = self.register_kind(reg)?;
        let raw = self.reg_value(builder, reg)?;
        if self.owns_register(reg) {
            self.compile_time_owned.insert(self.remap_reg(reg)?);
            Ok(raw)
        } else if kind == RawKind::OwnedVal {
            Ok(clone_owned_raw(builder, &self.helper_refs, raw))
        } else {
            promote_to_owned(builder, &self.helper_refs, kind, raw)
        }
    }

    /// Whether the access at `ip` may take the part it reads out of `object`,
    /// as a helper argument.
    fn takes_part(
        &self,
        builder: &mut FunctionBuilder<'_>,
        ip: usize,
        object: u32,
    ) -> cranelift_codegen::ir::Value {
        use crate::lang::moves::flag;
        let take = match self.move_flags(ip) {
            moves if moves & flag::PART != 0 => TAKE_PART,
            moves if moves & flag::FIELD != 0 => TAKE_FIELD,
            _ => 0,
        };
        let take = if self.owns_register(object) { take } else { 0 };
        builder.ins().iconst(types::I64, take)
    }

    /// Give the binding whose handle the `LoadVar` before the access at `ip`
    /// moved to register `object` (`moves::flag::FIELD`) that handle back,
    /// with what the access left of the object.
    fn hand_back(
        &mut self,
        builder: &mut FunctionBuilder<'_>,
        ip: usize,
        object: u32,
        instructions: &[Instruction],
    ) -> Result<(), String> {
        if self.move_flags(ip) & crate::lang::moves::flag::FIELD == 0 {
            return Ok(());
        }
        let Some(Instruction::LoadVar { var_name, .. }) = instructions.get(ip.wrapping_sub(1))
        else {
            return Err("JIT field move without its load".to_string());
        };
        let name = constant_string(self.program, *var_name)?;
        if let Some(&(var, RawKind::OwnedVal)) = self.locals.get(name) {
            let handle = self.reg_value(builder, object)?;
            var.set(builder, handle);
            self.clear_register(builder, object)?;
        }
        Ok(())
    }

    /// Empty `reg` once its handle has been handed on: it holds nothing to
    /// release, and nothing reads it again.
    fn clear_register(
        &mut self,
        builder: &mut FunctionBuilder<'_>,
        reg: u32,
    ) -> Result<(), String> {
        let zero = builder.ins().iconst(types::I64, 0);
        let idx = self.remap_reg(reg)?;
        self.registers[idx].set(builder, zero);
        self.emptied.push(idx);
        Ok(())
    }

    /// The registers the instruction at `ip` is the last to read, by its plan
    /// entry.
    fn dead_registers(&self, ip: usize) -> Vec<usize> {
        use crate::lang::moves::flag;
        let moves = self.move_flags(ip);
        if moves & (flag::FIRST | flag::SECOND | flag::THIRD | flag::RANGE) == 0 {
            return Vec::new();
        }
        let Some(operands) = self.planned.get(ip).and_then(crate::lang::moves::operands) else {
            return Vec::new();
        };
        let single = operands
            .reads
            .iter()
            .enumerate()
            .filter(|(position, _)| moves & (1 << position) != 0)
            .filter_map(|(_, &reg)| reg);
        let range = operands
            .range
            .filter(|_| moves & flag::RANGE != 0)
            .into_iter()
            .flat_map(|(start, count)| start..start + count);
        single
            .chain(range)
            .filter_map(|reg| self.remap_reg(reg).ok())
            .collect()
    }

    /// Release the values the instruction at `ip` was the last to read, as
    /// the interpreter does after running it (`release_operands`), except
    /// those it handed on. What an instruction makes shares the storage of
    /// what it read (a field, a merged map, a constructed value's fields), so
    /// a register that kept its handle would have the next write to it copy
    /// the collection.
    fn release_dead_operands(&self, builder: &mut FunctionBuilder<'_>, ip: usize) {
        for idx in self.dead_registers(ip) {
            if self.owns_index(idx) && !self.emptied.contains(&idx) {
                self.release_index(builder, idx);
            }
        }
    }

    /// Release what the register at `idx` owns, and leave it empty.
    fn release_index(&self, builder: &mut FunctionBuilder<'_>, idx: usize) {
        drop_owned_var(builder, &self.helper_refs, self.registers[idx]);
        let empty = builder.ins().iconst(types::I64, 0);
        self.registers[idx].set(builder, empty);
    }

    fn remap_reg(&self, reg: u32) -> Result<usize, String> {
        remap_reg(&self.remap, reg)
    }

    fn define_register(
        &mut self,
        builder: &mut FunctionBuilder<'_>,
        dest: u32,
        kind: RawKind,
        value: cranelift_codegen::ir::Value,
    ) -> Result<(), String> {
        if kind == RawKind::OwnedVal {
            self.frame.owns(self.registers[self.remap_reg(dest)?]);
        }
        define_register(
            builder,
            &self.helper_refs,
            &self.remap,
            &self.registers,
            &mut self.register_kinds,
            &mut self.compile_time_owned,
            dest,
            kind,
            value,
        )
    }

    /// Define `dest` as `value`, a constant baked into the code: the code
    /// reads it and never releases it.
    fn define_baked(
        &mut self,
        builder: &mut FunctionBuilder<'_>,
        dest: u32,
        value: cranelift_codegen::ir::Value,
    ) -> Result<(), String> {
        define_register(
            builder,
            &self.helper_refs,
            &self.remap,
            &self.registers,
            &mut self.register_kinds,
            &mut self.compile_time_owned,
            dest,
            RawKind::OwnedVal,
            value,
        )?;
        self.compile_time_owned.insert(self.remap_reg(dest)?);
        Ok(())
    }

    /// End the instruction at `ip`: release what it was the last to read, and
    /// go on to the next one.
    fn jump_to_next(&self, builder: &mut FunctionBuilder<'_>, ip: usize) -> Result<(), String> {
        self.release_dead_operands(builder, ip);
        let next = self
            .blocks
            .get(ip + 1)
            .copied()
            .ok_or_else(|| "Instruction past end of block list".to_string())?;
        builder.ins().jump(next, &[]);
        Ok(())
    }

    fn reg_value(
        &self,
        builder: &mut FunctionBuilder<'_>,
        reg: u32,
    ) -> Result<cranelift_codegen::ir::Value, String> {
        Ok(self.registers[self.remap_reg(reg)?].get(builder))
    }

    /// Resolve a register as an `OwnedVal` pointer suitable for passing to a
    /// JIT helper that *borrows* its arguments (all `hot_jit_*` helpers clone
    /// what they keep and never consume a refcount).
    ///
    /// Returns `(ptr, temp)`. When the register already holds an `OwnedVal`,
    /// the register's pointer is passed through and `temp` is `None` — the
    /// register keeps the value alive across the call. When the register holds
    /// a scalar, it is boxed into a fresh `Arc<Val>` and `temp` is `Some(ptr)`;
    /// the caller must release it with [`drop_owned_raw`] after the helper
    /// call, otherwise one `Arc` leaks per execution.
    fn owned_operand(
        &self,
        builder: &mut FunctionBuilder<'_>,
        reg: u32,
    ) -> Result<
        (
            cranelift_codegen::ir::Value,
            Option<cranelift_codegen::ir::Value>,
        ),
        String,
    > {
        let kind = self.register_kind(reg)?;
        let raw = self.reg_value(builder, reg)?;
        if kind == RawKind::OwnedVal {
            Ok((raw, None))
        } else {
            let promoted = promote_to_owned(builder, &self.helper_refs, kind, raw)?;
            Ok((promoted, Some(promoted)))
        }
    }

    /// Release any temporaries produced by [`Self::owned_operand`].
    fn drop_owned_temps(
        &self,
        builder: &mut FunctionBuilder<'_>,
        temps: &[Option<cranelift_codegen::ir::Value>],
    ) {
        for temp in temps.iter().flatten() {
            drop_owned_raw(builder, &self.helper_refs, *temp);
        }
    }

    /// Build arg pairs buffer and emit a call_vm_by_name trampoline invocation
    /// for functions not found in program.functions (builtins like Vec, Str, etc.).
    #[allow(clippy::too_many_arguments)]
    fn emit_vm_callback_by_name(
        &mut self,
        builder: &mut FunctionBuilder<'_>,
        ip: Option<usize>,
        dest: u32,
        fn_name: &str,
        args_start: u32,
        args_count: u8,
        instructions: &[Instruction],
    ) -> Result<Option<cranelift_codegen::ir::Block>, String> {
        let count = usize::from(args_count);
        let pairs_slot = builder.create_sized_stack_slot(StackSlotData::new(
            StackSlotKind::ExplicitSlot,
            (count * 2 * 8) as u32,
            3,
        ));
        // Arguments nothing reads after the call go to the callee as they
        // are (see `emit_vm_callback`).
        let range_dead =
            ip.is_some_and(|ip| self.move_flags(ip) & crate::lang::moves::flag::RANGE != 0);
        let mut taken = Vec::new();
        for i in 0..count {
            let reg = args_start + i as u32;
            let kind = self.register_kind(reg)?;
            let raw = self.reg_value(builder, reg)?;
            let (eff_kind, eff_raw) =
                resolve_trampoline_arg(self.program, instructions, reg, kind, raw, builder);
            let give = range_dead
                && kind == RawKind::OwnedVal
                && eff_kind == RawKind::OwnedVal
                && self.owns_register(reg);
            if give {
                taken.push(reg);
            }
            let kind_val = builder.ins().iconst(
                types::I64,
                if give {
                    HELPER_VAL_KIND_OWNED_TAKE
                } else {
                    helper_value_kind(eff_kind)
                },
            );
            builder
                .ins()
                .stack_store(types::I64, kind_val, pairs_slot, (i * 2 * 8) as i32);
            // The trampoline only borrows OwnedVal args (decode_helper_val
            // clones out of them without consuming a refcount) and the source
            // register keeps the value alive across the call, so the pointer
            // is passed as-is. Cloning here leaked one strong count per owned
            // argument per call.
            builder
                .ins()
                .stack_store(types::I64, eff_raw, pairs_slot, (i * 2 * 8 + 8) as i32);
        }
        let args_buf_ptr = builder.ins().stack_addr(self.ptr_ty, pairs_slot, 0);
        let name_val = baked_owned_val(Val::Str(fn_name.to_string().into()));
        let name_ptr = builder.ins().iconst(types::I64, name_val);
        let count_val = builder.ins().iconst(types::I64, count as i64);
        let call = builder.ins().call(
            self.helper_refs.call_vm_by_name,
            &[name_ptr, args_buf_ptr, count_val, self.call_frame.depth],
        );
        let result_handle = builder.inst_results(call)[0];
        for reg in taken {
            self.clear_register(builder, reg)?;
        }
        let halt_block = emit_halt_check(builder, result_handle);
        self.define_register(builder, dest, RawKind::OwnedVal, result_handle)?;
        Ok(Some(halt_block))
    }

    /// Like emit_vm_callback_by_name but takes a runtime OwnedVal pointer for the function name.
    #[allow(clippy::too_many_arguments)]
    fn emit_vm_callback_by_name_raw(
        &mut self,
        builder: &mut FunctionBuilder<'_>,
        ip: Option<usize>,
        dest: u32,
        fn_name_ptr: cranelift_codegen::ir::Value,
        args_start: u32,
        args_count: u8,
        instructions: &[Instruction],
    ) -> Result<Option<cranelift_codegen::ir::Block>, String> {
        let count = usize::from(args_count);
        let pairs_slot = builder.create_sized_stack_slot(StackSlotData::new(
            StackSlotKind::ExplicitSlot,
            (count * 2 * 8) as u32,
            3,
        ));
        // Arguments nothing reads after the call go to the callee as they
        // are (see `emit_vm_callback`).
        let range_dead =
            ip.is_some_and(|ip| self.move_flags(ip) & crate::lang::moves::flag::RANGE != 0);
        let mut taken = Vec::new();
        for i in 0..count {
            let reg = args_start + i as u32;
            let kind = self.register_kind(reg)?;
            let raw = self.reg_value(builder, reg)?;
            let (eff_kind, eff_raw) =
                resolve_trampoline_arg(self.program, instructions, reg, kind, raw, builder);
            let give = range_dead
                && kind == RawKind::OwnedVal
                && eff_kind == RawKind::OwnedVal
                && self.owns_register(reg);
            if give {
                taken.push(reg);
            }
            let kind_val = builder.ins().iconst(
                types::I64,
                if give {
                    HELPER_VAL_KIND_OWNED_TAKE
                } else {
                    helper_value_kind(eff_kind)
                },
            );
            builder
                .ins()
                .stack_store(types::I64, kind_val, pairs_slot, (i * 2 * 8) as i32);
            // Borrow convention: the trampoline clones what it needs and the
            // source register keeps the value alive across the call, so no
            // extra refcount is taken here (cloning leaked one count per call).
            builder
                .ins()
                .stack_store(types::I64, eff_raw, pairs_slot, (i * 2 * 8 + 8) as i32);
        }
        let args_buf_ptr = builder.ins().stack_addr(self.ptr_ty, pairs_slot, 0);
        let count_val = builder.ins().iconst(types::I64, count as i64);
        let call = builder.ins().call(
            self.helper_refs.call_vm_by_name,
            &[fn_name_ptr, args_buf_ptr, count_val, self.call_frame.depth],
        );
        let result_handle = builder.inst_results(call)[0];
        for reg in taken {
            self.clear_register(builder, reg)?;
        }
        let halt_block = emit_halt_check(builder, result_handle);
        self.define_register(builder, dest, RawKind::OwnedVal, result_handle)?;
        Ok(Some(halt_block))
    }

    /// Build arg pairs buffer and emit a call_vm trampoline invocation.
    /// `ip` is the call instruction's, for its move plan entry, or `None`
    /// for a call the plan has no entry for: its arguments are all lent.
    #[allow(clippy::too_many_arguments)]
    fn emit_vm_callback(
        &mut self,
        builder: &mut FunctionBuilder<'_>,
        ip: Option<usize>,
        dest: u32,
        called_function_id: u32,
        args_start: u32,
        args_count: u8,
        instructions: &[Instruction],
    ) -> Result<Option<cranelift_codegen::ir::Block>, String> {
        let helper = if self.program.local_functions.contains(&called_function_id) {
            self.helper_refs.call_vm_local
        } else {
            self.helper_refs.call_vm
        };
        self.emit_vm_callback_with(
            builder,
            helper,
            ip,
            dest,
            called_function_id,
            args_start,
            args_count,
            instructions,
        )
    }

    /// [`Self::emit_vm_callback`] by way of `helper`.
    #[allow(clippy::too_many_arguments)]
    fn emit_vm_callback_with(
        &mut self,
        builder: &mut FunctionBuilder<'_>,
        helper: FuncRef,
        ip: Option<usize>,
        dest: u32,
        called_function_id: u32,
        args_start: u32,
        args_count: u8,
        instructions: &[Instruction],
    ) -> Result<Option<cranelift_codegen::ir::Block>, String> {
        let count = usize::from(args_count);
        let pairs_slot = builder.create_sized_stack_slot(StackSlotData::new(
            StackSlotKind::ExplicitSlot,
            (count * 2 * 8) as u32,
            3,
        ));
        // Arguments nothing reads after the call go to the callee as they
        // are (`HELPER_VAL_KIND_OWNED_TAKE`), as the interpreter gives up its
        // dead argument registers, so a writer the callee hands a collection
        // to writes it in place.
        let range_dead =
            ip.is_some_and(|ip| self.move_flags(ip) & crate::lang::moves::flag::RANGE != 0);
        let mut taken = Vec::new();
        for i in 0..count {
            let reg = args_start + i as u32;
            let kind = self.register_kind(reg)?;
            let raw = self.reg_value(builder, reg)?;
            let (eff_kind, eff_raw) =
                resolve_trampoline_arg(self.program, instructions, reg, kind, raw, builder);
            let give = range_dead
                && kind == RawKind::OwnedVal
                && eff_kind == RawKind::OwnedVal
                && self.owns_register(reg);
            let kind_val = builder.ins().iconst(
                types::I64,
                if give {
                    HELPER_VAL_KIND_OWNED_TAKE
                } else {
                    helper_value_kind(eff_kind)
                },
            );
            if give {
                taken.push(reg);
            }
            builder
                .ins()
                .stack_store(types::I64, kind_val, pairs_slot, (i * 2 * 8) as i32);
            // Borrow convention, for the arguments not given up: the
            // trampoline clones what it needs and the source register keeps
            // the value alive across the call, so no extra refcount is taken
            // here (cloning leaked one count per call).
            builder
                .ins()
                .stack_store(types::I64, eff_raw, pairs_slot, (i * 2 * 8 + 8) as i32);
        }
        let args_buf_ptr = builder.ins().stack_addr(self.ptr_ty, pairs_slot, 0);
        let by_name = ip
            .and_then(|ip| instructions.get(ip))
            .is_some_and(|call| matches!(call, Instruction::Call { .. }));
        let callee = i64::from(called_function_id) | if by_name { CALLED_BY_NAME } else { 0 };
        let fn_id_val = builder.ins().iconst(types::I64, callee);
        let count_val = builder.ins().iconst(types::I64, count as i64);
        let call = builder.ins().call(
            helper,
            &[fn_id_val, args_buf_ptr, count_val, self.call_frame.depth],
        );
        let result_handle = builder.inst_results(call)[0];
        for reg in taken {
            self.clear_register(builder, reg)?;
        }
        let halt_block = emit_halt_check(builder, result_handle);
        self.define_register(builder, dest, RawKind::OwnedVal, result_handle)?;
        Ok(Some(halt_block))
    }

    /// Try a fused run of `plan`, whose first stage is the next instruction,
    /// and go on in a new block for a de-opt, where the stages are emitted.
    /// `None` when the run's source isn't in a form the helper reads.
    fn begin_fused_run(
        &mut self,
        builder: &mut FunctionBuilder<'_>,
        plan: &PipelinePlan,
    ) -> Result<Option<OpenFusedRun>, String> {
        let source: Vec<u32> = match plan.range_source {
            Some(range) => (0..u32::from(range.args_count))
                .map(|i| range.args_start + i)
                .collect(),
            None => vec![plan.source_reg],
        };
        for &reg in &source {
            if !matches!(
                self.register_kind(reg),
                Ok(RawKind::Int | RawKind::Bool | RawKind::Dec | RawKind::Null | RawKind::OwnedVal)
            ) {
                return Ok(None);
            }
        }
        let slot = builder.create_sized_stack_slot(StackSlotData::new(
            StackSlotKind::ExplicitSlot,
            (source.len() * 2 * 8) as u32,
            3,
        ));
        for (i, &reg) in source.iter().enumerate() {
            let (tag, raw) = encode_helper_val_operand(
                builder,
                &self.remap,
                &self.registers,
                &self.register_kinds,
                reg,
            )?;
            builder
                .ins()
                .stack_store(types::I64, tag, slot, (i * 2 * 8) as i32);
            builder
                .ins()
                .stack_store(types::I64, raw, slot, (i * 2 * 8 + 8) as i32);
        }
        let plan_ptr = owned_fused_plan(plan.clone());
        let plan_val = builder.ins().iconst(types::I64, plan_ptr as i64);
        let args_ptr = builder.ins().stack_addr(self.ptr_ty, slot, 0);
        let count = builder.ins().iconst(types::I64, source.len() as i64);
        let call = builder.ins().call(
            self.helper_refs.run_fused_pipeline,
            &[plan_val, args_ptr, count],
        );
        let result = builder.inst_results(call)[0];

        let produced = builder.create_block();
        let stages = builder.create_block();
        builder.ins().brif(result, produced, &[], stages, &[]);
        builder.switch_to_block(stages);
        builder.seal_block(stages);
        Ok(Some(OpenFusedRun {
            first_ip: plan.first_stage_ip,
            resume_ip: plan.last_stage_ip + 1,
            result_reg: plan.result_reg,
            produced,
            result,
            kinds_before: self.register_kinds.clone(),
            compile_time_owned_before: self.compile_time_owned.clone(),
        }))
    }

    /// Emit the path of a fused run that produced its result, now that the
    /// stages are emitted, and join it to theirs. From here on the code treats
    /// the registers as the stages left them, so this path has to leave the same
    /// ownership: nothing after the pipeline reads what the stages wrote except
    /// the result, but it does release what they own. What the stages were the
    /// last to read, such as the source, is released here as they release it.
    fn finish_fused_run(
        &mut self,
        builder: &mut FunctionBuilder<'_>,
        run: OpenFusedRun,
    ) -> Result<(), String> {
        builder.switch_to_block(run.produced);
        builder.seal_block(run.produced);
        let result_idx = self.remap_reg(run.result_reg)?;
        let empty = builder.ins().iconst(types::I64, 0);
        let last_read: AHashSet<usize> = (run.first_ip..run.resume_ip)
            .flat_map(|ip| self.dead_registers(ip))
            .collect();
        for idx in 0..self.registers.len() {
            let owned_before = run.kinds_before[idx] == Some(RawKind::OwnedVal)
                && !run.compile_time_owned_before.contains(&idx);
            let owned_after = self.owns_index(idx);
            // The stages replaced what this register owned; here it is still
            // there. Releasing an empty register does nothing.
            if owned_before && (!owned_after || idx == result_idx) {
                drop_owned_var(builder, &self.helper_refs, self.registers[idx]);
            } else if owned_before && last_read.contains(&idx) {
                self.release_index(builder, idx);
            }
            if !owned_before && owned_after {
                self.registers[idx].set(builder, empty);
            }
        }
        let owned_result = !self.compile_time_owned.contains(&result_idx);
        let value = match self.register_kinds[result_idx] {
            Some(RawKind::OwnedVal) if owned_result => run.result,
            // `length` over the stages' result is lowered to a raw count.
            Some(RawKind::Int) => {
                let call = builder
                    .ins()
                    .call(self.helper_refs.take_owned_int, &[run.result]);
                builder.inst_results(call)[0]
            }
            other => {
                return Err(unsupported_jit_bailout(
                    "fused_result_kind",
                    format!("JIT cannot hold a fused pipeline's result as {other:?}"),
                ));
            }
        };
        self.registers[result_idx].set(builder, value);
        let resume = self.blocks[run.resume_ip];
        builder.ins().jump(resume, &[]);
        Ok(())
    }

    /// Try all call resolution strategies for a named function call (Call instruction).
    /// Returns Ok(true) if handled, Ok(false) if unhandled.
    #[allow(clippy::too_many_arguments)]
    fn emit_call(
        &mut self,
        builder: &mut FunctionBuilder<'_>,
        ip: usize,
        dest: u32,
        fn_reg: u32,
        args_start: u32,
        args_count: u8,
        instructions: &[Instruction],
    ) -> Result<bool, String> {
        let fn_name = match resolve_const_function_name(instructions, self.program, ip, fn_reg) {
            Some(name) => name,
            None => {
                let (fn_owned, fn_temp) = self.owned_operand(builder, fn_reg)?;
                let halt_block = self.emit_vm_callback_by_name_raw(
                    builder,
                    Some(ip),
                    dest,
                    fn_owned,
                    args_start,
                    args_count,
                    instructions,
                )?;
                self.drop_owned_temps(builder, &[fn_temp]);
                self.jump_to_next(builder, ip)?;
                if let Some(halt_block) = halt_block {
                    self.emit_halt_return(builder, halt_block);
                }
                return Ok(true);
            }
        };
        // 0. A call through a local or parameter, such as a `Fn` parameter,
        // calls its value, as the interpreter does. Resolving the name could
        // reach another function with the same short name instead.
        if !fn_name.starts_with("::")
            && let Some(&(var, kind)) = self.locals.get(fn_name.as_str())
        {
            if kind != RawKind::OwnedVal {
                return Err(format!("JIT call through non-function local '{}'", fn_name));
            }
            let function = var.get(builder);
            let halt_block = self.emit_vm_callback_by_name_raw(
                builder,
                Some(ip),
                dest,
                function,
                args_start,
                args_count,
                instructions,
            )?;
            self.jump_to_next(builder, ip)?;
            if let Some(halt_block) = halt_block {
                self.emit_halt_return(builder, halt_block);
            }
            return Ok(true);
        }
        // 1. Try core intrinsic (explicit allowlist — deterministic)
        let err_use = self.intrinsic_err_use(&fn_name, instructions, ip, dest);
        if let Some((result_kind, raw, exits)) = try_lower_known_core_call(
            builder,
            self.ptr_ty,
            self.helper_refs,
            &self.remap,
            self.program,
            &self.registers,
            &self.register_kinds,
            &fn_name,
            args_start,
            args_count,
            err_use,
        )? {
            self.define_register(builder, dest, result_kind, raw)?;
            self.jump_to_next(builder, ip)?;
            self.finish_numeric_exits(builder, exits);
            return Ok(true);
        }
        // Other operands reach the native function through the VM by name,
        // not the overload that declares it. (`lt(x)` and the like are
        // ordinary calls.)
        if known_core_call(&fn_name).is_some_and(|core| core.runs_natively_at(args_count)) {
            let halt_block = self.emit_vm_callback_by_name(
                builder,
                Some(ip),
                dest,
                &fn_name,
                args_start,
                args_count,
                instructions,
            )?;
            self.jump_to_next(builder, ip)?;
            if let Some(halt_block) = halt_block {
                self.emit_halt_return(builder, halt_block);
            }
            return Ok(true);
        }
        // The function the interpreter's lookup reaches, when it is known
        // here: a qualified name, or the core function an unqualified name
        // the caller's namespace doesn't rebind calls. Any other call goes
        // through the VM by name, which resolves aliases, imports and
        // top-level lambdas as the interpreter does.
        let resolved_fid = self.call_scope.resolve(self.program, &fn_name, args_count);
        // 2. Try lazy branch inlining (only with deterministically resolved ID)
        if let Some(called_fid) = resolved_fid
            && let Some((result_kind, result_val)) = try_inline_lazy_branch_call(
                builder,
                self,
                called_fid as u32,
                args_start,
                args_count,
                self.numeric_err_use(instructions, ip, dest),
            )?
        {
            // An inlined branch that calls this function back reads that
            // call's result as the predicted return kind.
            if (args_start..args_start + u32::from(args_count)).any(|reg| {
                self.thunk_registry.get(&reg).is_some_and(|thunk| {
                    thunk_calls_function(self.program, self.function_id, thunk, self.call_scope)
                })
            }) {
                self.relies_on_expected_return = true;
            }
            self.define_register(builder, dest, result_kind, result_val)?;
            self.jump_to_next(builder, ip)?;
            return Ok(true);
        }
        // 3. Try self-recursive by name (only with deterministically resolved ID)
        if let Some(called_fid) = resolved_fid
            && called_fid as u32 == self.function_id
            && self.call_scope.native_self_calls()
        {
            self.emit_self_call(builder, ip, dest, args_start, args_count, instructions)?;
            return Ok(true);
        }
        // 4. VM callback — deterministic resolution by the VM's unified_function_lookup
        let halt_block = if let Some(called_fid) = resolved_fid {
            self.emit_vm_callback(
                builder,
                Some(ip),
                dest,
                called_fid as u32,
                args_start,
                args_count,
                instructions,
            )?
        } else {
            self.emit_vm_callback_by_name(
                builder,
                Some(ip),
                dest,
                &fn_name,
                args_start,
                args_count,
                instructions,
            )?
        };
        self.jump_to_next(builder, ip)?;
        if let Some(halt_block) = halt_block {
            self.emit_halt_return(builder, halt_block);
        }
        Ok(true)
    }

    /// Try all call resolution strategies for a CallUserFunction instruction.
    /// Returns Ok(true) if handled, Ok(false) if it's a self-recursive call
    /// that the caller should handle (e.g. TailCall in body).
    #[allow(clippy::too_many_arguments)]
    fn emit_call_user_function(
        &mut self,
        builder: &mut FunctionBuilder<'_>,
        ip: usize,
        dest: u32,
        called_function_id: u32,
        args_start: u32,
        args_count: u8,
        instructions: &[Instruction],
    ) -> Result<bool, String> {
        if called_function_id == self.function_id && self.call_scope.native_self_calls() {
            return Ok(false);
        }
        // Try lazy branch inlining
        if let Some((result_kind, result_val)) = try_inline_lazy_branch_call(
            builder,
            self,
            called_function_id,
            args_start,
            args_count,
            self.numeric_err_use(instructions, ip, dest),
        )? {
            // An inlined branch that calls this function back reads that
            // call's result as the predicted return kind.
            if (args_start..args_start + u32::from(args_count)).any(|reg| {
                self.thunk_registry.get(&reg).is_some_and(|thunk| {
                    thunk_calls_function(self.program, self.function_id, thunk, self.call_scope)
                })
            }) {
                self.relies_on_expected_return = true;
            }
            self.define_register(builder, dest, result_kind, result_val)?;
            self.jump_to_next(builder, ip)?;
            return Ok(true);
        }
        // Try core intrinsic
        let callee_fn_name = self
            .program
            .functions
            .get(called_function_id as usize)
            .map(|f| f.name.as_str())
            .unwrap_or("");
        let err_use = self.intrinsic_err_use(callee_fn_name, instructions, ip, dest);
        if let Some((result_kind, raw, exits)) = try_lower_known_core_call(
            builder,
            self.ptr_ty,
            self.helper_refs,
            &self.remap,
            self.program,
            &self.registers,
            &self.register_kinds,
            callee_fn_name,
            args_start,
            args_count,
            err_use,
        )? {
            self.define_register(builder, dest, result_kind, raw)?;
            self.jump_to_next(builder, ip)?;
            self.finish_numeric_exits(builder, exits);
            return Ok(true);
        }
        // Fall back to VM callback. The VM's call entry takes the proofs of
        // a `ProvenArgs` just before this call, as for an interpreted caller.
        if let Some(Instruction::ProvenArgs { function_id, mask }) =
            ip.checked_sub(1).and_then(|prev| instructions.get(prev))
            && *function_id == called_function_id
        {
            let id = builder.ins().iconst(types::I64, i64::from(*function_id));
            let mask = builder.ins().iconst(types::I64, *mask as i64);
            builder
                .ins()
                .call(self.helper_refs.set_pending_proven, &[id, mask]);
        }
        let halt_block = self.emit_vm_callback(
            builder,
            Some(ip),
            dest,
            called_function_id,
            args_start,
            args_count,
            instructions,
        )?;
        self.jump_to_next(builder, ip)?;
        if let Some(halt_block) = halt_block {
            self.emit_halt_return(builder, halt_block);
        }
        Ok(true)
    }

    /// A direct self-call bypasses the VM's call dispatch, which samples
    /// cancellation. Sample it here by depth instead: a call from every
    /// eighth level polls, so deep or branching recursion still notices a
    /// cancellation while most frames make no helper call.
    fn emit_self_call_cancel_poll(&self, builder: &mut FunctionBuilder<'_>) {
        let level = builder.ins().band_imm_u(self.call_frame.depth, 7);
        let due =
            builder
                .ins()
                .icmp_imm_s(cranelift_codegen::ir::condcodes::IntCC::Equal, level, 0);
        let poll = builder.create_block();
        let resume = builder.create_block();
        builder.ins().brif(due, poll, &[], resume, &[]);
        builder.switch_to_block(poll);
        builder.seal_block(poll);
        let call = builder.ins().call(self.helper_refs.poll_cancel, &[]);
        let result = builder.inst_results(call)[0];
        let halt = emit_halt_check(builder, result);
        let checked = builder.current_block().unwrap();
        self.emit_halt_return(builder, halt);
        builder.switch_to_block(checked);
        builder.ins().jump(resume, &[]);
        builder.switch_to_block(resume);
        builder.seal_block(resume);
    }

    /// How each argument of a self call meets its parameter, or `None` when one
    /// can't without the VM's call.
    fn fit_self_call_args(&self, args_start: u32) -> Result<Option<Vec<ArgFit>>, String> {
        let mut fits = Vec::with_capacity(self.signature.args.len());
        for (idx, tag) in self.signature.args.iter().enumerate() {
            let param = tag
                .raw_kind()
                .ok_or_else(|| "Unsupported recursive JIT arg kind".to_string())?;
            let actual = self.register_kind(args_start + idx as u32)?;
            fits.push(match (param, actual) {
                (RawKind::OwnedVal, RawKind::OwnedVal) => ArgFit::Owned,
                (RawKind::OwnedVal, _) => ArgFit::Boxed,
                _ if param == actual => ArgFit::Raw,
                // A `Result` parameter takes its argument as it is, an Err
                // included: unboxing it here would consume the Result and
                // halt on an Err the function means to inspect.
                (
                    RawKind::Int | RawKind::Bool | RawKind::Dec | RawKind::Null,
                    RawKind::OwnedVal,
                ) if !self.error_capture_active
                    && !self
                        .program
                        .result_params
                        .get(&self.function_id)
                        .is_some_and(|flags| flags.get(idx).copied().unwrap_or(false)) =>
                {
                    ArgFit::Unboxed
                }
                _ => return Ok(None),
            });
        }
        Ok(Some(fits))
    }

    /// Prepare the arguments of a self call as the interpreter's call prepares
    /// them (Ok unwraps, Err halts), left to right, before any arrow runs, then
    /// run the arrows: the first Err halts whatever the arguments after it
    /// hold. A halt releases what earlier arguments made and leaves.
    ///
    /// Gives a value per argument, `None` for a raw one passed as it is: an
    /// owned handle the call takes, or the raw value an [`ArgFit::Unboxed`]
    /// one held. Such an argument goes to the block returned here when it
    /// holds another type, for the caller to call through the VM.
    fn prepare_self_call_args(
        &self,
        builder: &mut FunctionBuilder<'_>,
        args_start: u32,
        fits: &[ArgFit],
    ) -> Result<PreparedArgs, String> {
        let mut values = vec![None; fits.len()];
        // The owned handles made so far, by argument.
        let mut made: Vec<(usize, cranelift_codegen::ir::Value)> = Vec::new();
        let mut halts = Vec::new();
        let mut through_vm = None;
        let owned: Vec<usize> = (0..fits.len())
            .filter(|&idx| matches!(fits[idx], ArgFit::Owned | ArgFit::Boxed))
            .collect();
        let last = fits.iter().rposition(|&fit| fit != ArgFit::Raw);
        let fused = self.fused_self_call_arrow(&owned, last);
        for (idx, &fit) in fits.iter().enumerate() {
            let reg = args_start + idx as u32;
            let earlier: Vec<_> = made.iter().map(|&(_, value)| value).collect();
            let callee = i64::from(self.function_id);
            match fit {
                ArgFit::Raw => {}
                ArgFit::Owned | ArgFit::Boxed => {
                    let (raw, temp) = self.owned_operand(builder, reg)?;
                    let arrows = self.self_call_prepare_arrows(idx, fused);
                    if temp.is_some() && arrows == param_arrows_code(ParamArrows::None) {
                        // A number, Bool or null just boxed has nothing to
                        // prepare.
                        made.push((idx, raw));
                        continue;
                    }
                    let callee = builder.ins().iconst(types::I64, callee);
                    let index = builder.ins().iconst(types::I64, idx as i64);
                    let arrows = builder.ins().iconst(types::I64, arrows);
                    let call = builder.ins().call(
                        self.helper_refs.self_call_owned_arg,
                        &[callee, index, arrows, raw],
                    );
                    let value = builder.inst_results(call)[0];
                    self.drop_owned_temps(builder, &[temp]);
                    halts.push((emit_halt_check(builder, value), earlier));
                    made.push((idx, value));
                }
                ArgFit::Unboxed => {
                    let param = self.signature.args[idx]
                        .raw_kind()
                        .ok_or_else(|| "Unsupported recursive JIT arg kind".to_string())?;
                    let raw = self.reg_value(builder, reg)?;
                    let out = if param == RawKind::Dec {
                        self.dec_slot(builder)
                    } else {
                        let slot = builder.create_sized_stack_slot(StackSlotData::new(
                            StackSlotKind::ExplicitSlot,
                            mem::size_of::<i64>() as u32,
                            3,
                        ));
                        builder.ins().stack_addr(self.ptr_ty, slot, 0)
                    };
                    let kind = builder.ins().iconst(types::I64, helper_value_kind(param));
                    let callee = builder.ins().iconst(types::I64, callee);
                    let index = builder.ins().iconst(types::I64, idx as i64);
                    let call = builder.ins().call(
                        self.helper_refs.owned_raw_arg,
                        &[callee, index, raw, kind, out],
                    );
                    let status = builder.inst_results(call)[0];
                    halts.push((emit_halt_check(builder, status), earlier.clone()));
                    let other_block = *through_vm.get_or_insert_with(|| builder.create_block());
                    // The way through the VM releases what earlier arguments
                    // made first.
                    let exit_block = if earlier.is_empty() {
                        other_block
                    } else {
                        builder.create_block()
                    };
                    let raw_block = builder.create_block();
                    builder.ins().brif(status, exit_block, &[], raw_block, &[]);
                    if exit_block != other_block {
                        builder.switch_to_block(exit_block);
                        builder.seal_block(exit_block);
                        for value in earlier {
                            drop_owned_raw(builder, &self.helper_refs, value);
                        }
                        builder.ins().jump(other_block, &[]);
                    }
                    builder.switch_to_block(raw_block);
                    builder.seal_block(raw_block);
                    values[idx] = Some(match param {
                        RawKind::Dec => out,
                        RawKind::Null => builder.ins().iconst(types::I64, 0),
                        _ => builder.ins().load(types::I64, MemFlagsData::new(), out, 0),
                    });
                }
            }
        }
        self.emit_self_call_arg_arrows(builder, self.function_id, &mut made, &mut halts, fused);
        // The halt exits, emitted out of line, then back to the call.
        if !halts.is_empty() {
            let resume = builder.create_block();
            builder.ins().jump(resume, &[]);
            for (halt_block, earlier) in halts {
                builder.switch_to_block(halt_block);
                builder.seal_block(halt_block);
                for value in earlier {
                    drop_owned_raw(builder, &self.helper_refs, value);
                }
                let return_block = builder.create_block();
                builder.ins().jump(return_block, &[]);
                self.emit_halt_return(builder, return_block);
            }
            builder.switch_to_block(resume);
            builder.seal_block(resume);
        }
        for (idx, value) in made {
            values[idx] = Some(value);
        }
        Ok((values, through_vm))
    }

    /// The address of a new stack slot for a Dec.
    fn dec_slot(&self, builder: &mut FunctionBuilder<'_>) -> cranelift_codegen::ir::Value {
        let slot = builder.create_sized_stack_slot(StackSlotData::new(
            StackSlotKind::ExplicitSlot,
            mem::size_of::<D256>() as u32,
            3,
        ));
        builder.ins().stack_addr(self.ptr_ty, slot, 0)
    }

    /// The implicit arrows that can reach parameter `idx` of a self call.
    fn self_call_param_arrows(&self, idx: usize) -> ParamArrows {
        let arrows = self.call_scope.names.param_arrows.get(idx);
        arrows.copied().unwrap_or(ParamArrows::None)
    }

    /// The argument of a self call whose arrow can run in the same helper
    /// call that prepares it: `last`, the last argument the call prepares,
    /// when it is in `owned_args` and the only one of `owned_args` an arrow
    /// can reach. Its arrow runs after every preparation and alone, as
    /// `emit_self_call_arg_arrows` would run it, one helper call sooner.
    fn fused_self_call_arrow(&self, owned_args: &[usize], last: Option<usize>) -> Option<usize> {
        let last = last.filter(|idx| owned_args.contains(idx))?;
        let mut reached = owned_args
            .iter()
            .filter(|&&idx| self.self_call_param_arrows(idx) != ParamArrows::None);
        (reached.next() == Some(&last) && reached.next().is_none()).then_some(last)
    }

    /// The `arrows` code with which a self call prepares argument `idx`.
    fn self_call_prepare_arrows(&self, idx: usize, fused: Option<usize>) -> i64 {
        if fused == Some(idx) {
            param_arrows_code(self.self_call_param_arrows(idx))
        } else {
            param_arrows_code(ParamArrows::None)
        }
    }

    /// Run the implicit arrows that can reach the parameters of a self call
    /// of `function_id` on its `prepared` owned arguments, each `(index,
    /// handle)`, left to right, once all of them are prepared, as the
    /// interpreter's `coerce_call_args` does. The handle the arrow gives back
    /// (the same one, or the converted value's) replaces the one it took. A
    /// halt is pushed to `halts` with every handle it must release. Emits
    /// nothing for parameters no arrow reaches.
    fn emit_self_call_arg_arrows(
        &self,
        builder: &mut FunctionBuilder<'_>,
        function_id: FunctionId,
        prepared: &mut [(usize, cranelift_codegen::ir::Value)],
        halts: &mut Vec<(
            cranelift_codegen::ir::Block,
            Vec<cranelift_codegen::ir::Value>,
        )>,
        fused: Option<usize>,
    ) {
        for i in 0..prepared.len() {
            let (idx, value) = prepared[i];
            let arrows = self.self_call_param_arrows(idx);
            if arrows == ParamArrows::None || fused == Some(idx) {
                continue;
            }
            let callee = builder.ins().iconst(types::I64, i64::from(function_id));
            let index = builder.ins().iconst(types::I64, idx as i64);
            let code = builder
                .ins()
                .iconst(types::I64, param_arrows_code(arrows) | PARAM_ARROWS_ONLY);
            let call = builder.ins().call(
                self.helper_refs.self_call_owned_arg,
                &[callee, index, code, value],
            );
            // The helper takes `value` unless it halts.
            let converted = builder.inst_results(call)[0];
            let held = prepared.iter().map(|&(_, value)| value).collect();
            halts.push((emit_halt_check(builder, converted), held));
            prepared[i].1 = converted;
        }
    }

    /// Emit a call of the function being compiled to itself, whose result is
    /// read as the predicted return kind.
    ///
    /// A raw result can't hold the Err the call may return instead. Where the
    /// Err is consumed or returned before anything else can be observed, that
    /// happens here; any other use needs it as a value, and the body has to
    /// be compiled with an owned result.
    fn emit_self_call(
        &mut self,
        builder: &mut FunctionBuilder<'_>,
        ip: usize,
        dest: u32,
        args_start: u32,
        args_count: u8,
        instructions: &[Instruction],
    ) -> Result<(), String> {
        if usize::from(args_count) != self.signature.args.len() {
            return Err("JIT self-recursive call arity mismatch".to_string());
        }
        let ret_kind = self
            .expected_return_kind
            .ok_or_else(|| kind_bailout("cannot tell what a self-call returns"))?;
        let owned_result = ret_kind == JitValueKind::OwnedVal;
        self.relies_on_expected_return = true;
        let fits = self.fit_self_call_args(args_start)?;
        let err_use = if owned_result {
            NumericErrUse::Kept
        } else {
            self.self_call_err_use(instructions, ip, dest)
        };
        if !owned_result
            && (matches!(err_use, NumericErrUse::Kept | NumericErrUse::Unread)
                || fits
                    .as_ref()
                    .is_none_or(|fits| fits.contains(&ArgFit::Unboxed)))
        {
            return Err(kind_bailout(format!(
                "a self-call's {ret_kind:?} result has to be an owned value here"
            )));
        }
        let Some(fits) = fits else {
            let halt_block = self.emit_vm_callback(
                builder,
                Some(ip),
                dest,
                self.function_id,
                args_start,
                args_count,
                instructions,
            )?;
            self.jump_to_next(builder, ip)?;
            if let Some(halt_block) = halt_block {
                self.emit_halt_return(builder, halt_block);
            }
            return Ok(());
        };
        self.emit_self_call_cancel_poll(builder);
        let (prepared, through_vm) = self.prepare_self_call_args(builder, args_start, &fits)?;
        // The call has references of its own to its owned arguments. The
        // registers give theirs up before it runs, or its first write to a
        // collection among them would copy it at every level.
        self.release_dead_operands(builder, ip);
        for idx in 0..u32::from(args_count) {
            self.emptied.push(self.remap_reg(args_start + idx)?);
        }
        let (raw, error_block, error_val) =
            self.emit_native_self_call(builder, args_start, &prepared, ret_kind)?;
        let done = if owned_result {
            let done = builder.create_block();
            builder.append_block_param(done, types::I64);
            builder.ins().jump(done, &[raw.into()]);
            Some(done)
        } else {
            self.define_register(builder, dest, ret_kind.raw_kind(), raw)?;
            self.jump_to_next(builder, ip)?;
            None
        };

        builder.switch_to_block(error_block);
        builder.seal_block(error_block);
        if let Some(done) = done {
            // The call halted, or returned an Err, which is its result.
            let call = builder
                .ins()
                .call(self.helper_refs.call_halted, &[error_val]);
            let halted = builder.inst_results(call)[0];
            let halt_block = builder.create_block();
            builder
                .ins()
                .brif(halted, halt_block, &[], done, &[error_val.into()]);
            builder.switch_to_block(halt_block);
            builder.seal_block(halt_block);
            self.emit_exit(builder, error_val);
        } else {
            let result = match err_use {
                NumericErrUse::Consumed(consumer) => {
                    emit_consume_err(builder, &self.helper_refs, error_val, consumer)
                }
                _ => error_val,
            };
            self.emit_exit(builder, result);
        }

        // An argument of another type than the parameter: this call goes
        // through the VM. Both ways define `dest`, from the same state.
        if let Some(other_block) = through_vm {
            let kinds = self.register_kinds.clone();
            let baked = self.compile_time_owned.clone();
            builder.switch_to_block(other_block);
            builder.seal_block(other_block);
            let halt_block = self.emit_vm_callback(
                builder,
                Some(ip),
                dest,
                self.function_id,
                args_start,
                args_count,
                instructions,
            )?;
            self.jump_to_next(builder, ip)?;
            if let Some(halt_block) = halt_block {
                self.emit_halt_return(builder, halt_block);
            }
            self.register_kinds = kinds;
            self.compile_time_owned = baked;
        }

        if let Some(done) = done {
            builder.switch_to_block(done);
            builder.seal_block(done);
            let result = builder.block_params(done)[0];
            self.define_register(builder, dest, RawKind::OwnedVal, result)?;
            self.jump_to_next(builder, ip)?;
        }
        Ok(())
    }

    /// Call the compiled function itself with the arguments at `args_start`,
    /// or the values prepared for them. Leaves the builder where the call
    /// returned a result, and gives it with the block for a call that didn't
    /// and the status word it left.
    fn emit_native_self_call(
        &self,
        builder: &mut FunctionBuilder<'_>,
        args_start: u32,
        prepared: &[Option<cranelift_codegen::ir::Value>],
        ret_kind: JitValueKind,
    ) -> Result<
        (
            cranelift_codegen::ir::Value,
            cranelift_codegen::ir::Block,
            cranelift_codegen::ir::Value,
        ),
        String,
    > {
        let slot = builder.create_sized_stack_slot(StackSlotData::new(
            StackSlotKind::ExplicitSlot,
            self.arg_layout.size as u32,
            3,
        ));
        for (idx, tag) in self.signature.args.iter().enumerate() {
            let offset = self.arg_layout.offset(idx)? as i32;
            let raw = match prepared[idx] {
                Some(value) => value,
                None => self.reg_value(builder, args_start + idx as u32)?,
            };
            match tag.raw_kind() {
                Some(RawKind::Dec) => {
                    let dst = builder.ins().stack_addr(self.ptr_ty, slot, offset);
                    builder.ins().call(self.helper_refs.copy_dec, &[raw, dst]);
                }
                Some(RawKind::Null) => {
                    let zero = builder.ins().iconst(types::I64, 0);
                    builder.ins().stack_store(self.ptr_ty, zero, slot, offset);
                }
                _ => {
                    builder.ins().stack_store(self.ptr_ty, raw, slot, offset);
                }
            }
        }
        let arg_ptr = builder.ins().stack_addr(self.ptr_ty, slot, 0);
        let result_slot = builder.create_sized_stack_slot(StackSlotData::new(
            StackSlotKind::ExplicitSlot,
            AbiLayout::for_result(ret_kind).size as u32,
            3,
        ));
        let result_ptr = builder.ins().stack_addr(self.ptr_ty, result_slot, 0);
        let next_depth = builder.ins().iadd_imm_s(self.call_frame.depth, 1);
        self.call_frame.count_call(builder);
        let mut args = vec![arg_ptr, result_ptr, next_depth, self.call_frame.stack_limit];
        args.extend(self.call_frame.counter);
        let call = builder.ins().call(self.self_func_ref, &args);
        let status = builder.inst_results(call)[0];
        let error_block = builder.create_block();
        let ok_block = builder.create_block();
        builder.ins().brif(status, error_block, &[], ok_block, &[]);
        builder.switch_to_block(ok_block);
        builder.seal_block(ok_block);
        let result = if ret_kind == JitValueKind::Dec {
            let dec_ptr = self.dec_slot(builder);
            builder
                .ins()
                .call(self.helper_refs.copy_dec, &[result_ptr, dec_ptr]);
            dec_ptr
        } else {
            builder
                .ins()
                .load(types::I64, MemFlagsData::new(), result_ptr, 0)
        };
        Ok((result, error_block, status))
    }

    /// Fill a comparison halt block (see `emit_halt_check`): a Result.Err
    /// operand tripped the strict-argument law inside a bare-bool helper.
    /// Materialize the failure as an Err value and return it from the frame,
    /// mirroring the interpreter's halt.
    fn emit_halt_return(
        &self,
        builder: &mut FunctionBuilder<'_>,
        halt_block: cranelift_codegen::ir::Block,
    ) {
        self.emit_halt_return_excluding(builder, halt_block, &[]);
    }

    /// Return the failure when a helper's `result` is the halt sentinel, and
    /// go on in a new block otherwise. The exit releases the registers as
    /// they are now, so an instruction that writes the result over one of
    /// its operands (`MergeMaps`, `VecAppend`) emits it before doing so: on
    /// that path the operand keeps its old value and kind.
    fn emit_halt_exit_before_redefining(
        &self,
        builder: &mut FunctionBuilder<'_>,
        result: cranelift_codegen::ir::Value,
    ) {
        let halt_block = builder.create_block();
        let cont_block = builder.create_block();
        let is_halt = builder.ins().icmp_imm_s(
            cranelift_codegen::ir::condcodes::IntCC::Equal,
            result,
            HALT_SENTINEL,
        );
        builder
            .ins()
            .brif(is_halt, halt_block, &[], cont_block, &[]);
        self.emit_halt_return(builder, halt_block);
        builder.switch_to_block(cont_block);
        builder.seal_block(cont_block);
    }

    fn emit_halt_return_excluding(
        &self,
        builder: &mut FunctionBuilder<'_>,
        halt_block: cranelift_codegen::ir::Block,
        excluded_registers: &[usize],
    ) {
        builder.switch_to_block(halt_block);
        builder.seal_block(halt_block);
        let call = builder.ins().call(self.helper_refs.failure_err, &[]);
        let err_val = builder.inst_results(call)[0];
        // These hold nothing on this path. Emptied rather than left out, so
        // that the exit releases the same places as its neighbours and can
        // share their code.
        let empty = builder.ins().iconst(types::I64, 0);
        for &idx in excluded_registers {
            self.registers[idx].set(builder, empty);
        }
        self.emit_exit(builder, err_val);
    }

    /// Finish the exits a numeric op left: return the failure of a halt, or
    /// the value an Err exit carries.
    fn finish_numeric_exits(&self, builder: &mut FunctionBuilder<'_>, exits: NumericExits) {
        if let Some(halt_block) = exits.halt {
            self.emit_halt_return(builder, halt_block);
        }
        if let Some((block, value)) = exits.ret {
            builder.switch_to_block(block);
            builder.seal_block(block);
            let value = builder.use_var(value);
            self.emit_exit(builder, value);
        }
    }

    /// How the result of the numeric op at `ip` is used (see `numeric_err`).
    fn numeric_err_use(&self, instructions: &[Instruction], ip: usize, dest: u32) -> NumericErrUse {
        self.err_use(instructions, ip, dest, None)
    }

    /// How the result of the self call at `ip` is used.
    ///
    /// In a body that only computes, a later self call on the way to where the
    /// result is consumed doesn't count as another use, or `add(fib(sub(n, 1)),
    /// fib(sub(n, 2)))` would need the first result boxed. Nothing else that
    /// call does can be observed: both ways the run halts, with this Err rather
    /// than one the later call would have halted on first.
    fn self_call_err_use(
        &self,
        instructions: &[Instruction],
        ip: usize,
        dest: u32,
    ) -> NumericErrUse {
        let quiet = self.only_computes.then_some(self.function_id);
        self.err_use(instructions, ip, dest, quiet)
    }

    fn err_use(
        &self,
        instructions: &[Instruction],
        ip: usize,
        dest: u32,
        quiet_callee: Option<FunctionId>,
    ) -> NumericErrUse {
        // Under an error capture, a consumed Err doesn't halt.
        if self.error_capture_active {
            return NumericErrUse::Kept;
        }
        let plain_register = |reg: u32| {
            register_kind(&self.remap, &self.register_kinds, reg)
                .is_ok_and(|kind| kind != RawKind::OwnedVal)
        };
        let plain_local = |name: &str| {
            self.locals
                .get(name)
                .map(|(_, kind)| *kind != RawKind::OwnedVal)
        };
        let resolve_call =
            |name: &str, arity: u8| self.call_scope.resolve(self.program, name, arity);
        numeric_err_use(
            &ErrUseScope {
                program: self.program,
                instructions,
                returned: self.returned_use,
                plain_register: &plain_register,
                plain_local: &plain_local,
                resolve_call: &resolve_call,
                quiet_callee,
            },
            ip,
            dest,
        )
    }

    /// `numeric_err_use` for a call to an arithmetic intrinsic or `length`;
    /// any other call makes no Err of its own.
    fn intrinsic_err_use(
        &self,
        callee: &str,
        instructions: &[Instruction],
        ip: usize,
        dest: u32,
    ) -> NumericErrUse {
        match known_core_call(callee) {
            Some(
                KnownCoreCall::Add
                | KnownCoreCall::Sub
                | KnownCoreCall::Mul
                | KnownCoreCall::Mod
                | KnownCoreCall::Div
                | KnownCoreCall::Length,
            ) => self.numeric_err_use(instructions, ip, dest),
            _ => NumericErrUse::Kept,
        }
    }

    /// Emit an error check for ReturnIfErr. If the source register is not OwnedVal,
    /// emits a jump to the next instruction and returns None. Otherwise, calls
    /// `hot_jit_is_err` and branches: error goes to a new error block, ok goes to next.
    /// Returns `Some((error_block, raw_value))` when the caller must fill in the error block.
    fn emit_err_check(
        &self,
        builder: &mut FunctionBuilder<'_>,
        ip: usize,
        src: u32,
    ) -> Result<Option<(cranelift_codegen::ir::Block, cranelift_codegen::ir::Value)>, String> {
        let kind = self.register_kind(src)?;
        if kind != RawKind::OwnedVal {
            self.jump_to_next(builder, ip)?;
            return Ok(None);
        }
        let raw = self.reg_value(builder, src)?;
        let call = builder.ins().call(self.helper_refs.is_err, &[raw]);
        let is_err_result = builder.inst_results(call)[0];
        let zero = builder.ins().iconst(types::I64, 0);
        let is_err_flag = builder.ins().icmp(
            cranelift_codegen::ir::condcodes::IntCC::NotEqual,
            is_err_result,
            zero,
        );
        let error_block = builder.create_block();
        let next = self
            .blocks
            .get(ip + 1)
            .copied()
            .ok_or_else(|| "ReturnIfErr at end of block list".to_string())?;
        builder.ins().brif(is_err_flag, error_block, &[], next, &[]);
        Ok(Some((error_block, raw)))
    }

    /// Leave the compiled function with `result`, its status word, after
    /// releasing everything the code holds here.
    fn emit_exit(&self, builder: &mut FunctionBuilder<'_>, result: cranelift_codegen::ir::Value) {
        let held = self.held_places();
        if let Some(exits) = &self.frame.exits {
            exits
                .borrow_mut()
                .leave(builder, &self.helper_refs, &held, result);
            return;
        }
        self.frame.releases_inline(held.len());
        for place in held {
            drop_owned_var(builder, &self.helper_refs, place);
        }
        builder.ins().return_(&[result]);
    }

    /// The registers that hold a value of the code's own here.
    fn owned_registers(&self) -> impl Iterator<Item = usize> + '_ {
        self.register_kinds
            .iter()
            .enumerate()
            .filter(|&(idx, kind)| {
                *kind == Some(RawKind::OwnedVal) && !self.compile_time_owned.contains(&idx)
            })
            .map(|(idx, _)| idx)
    }

    /// Every place the code owns a value in here, or holds nothing: owned
    /// registers, the bindings in scope and those of enclosing scopes that an
    /// inner binding of the same name hides, open accumulators, and for an
    /// inlined argument, what the body around it holds.
    fn held_places(&self) -> Vec<Place> {
        let mut seen = AHashSet::new();
        self.owned_registers()
            .map(|idx| self.registers[idx])
            .chain(self.owned_local_places())
            .chain(self.open_accumulators.iter().copied())
            .chain(self.outer_held.iter().copied())
            .filter(|&place| seen.insert(place))
            .collect()
    }

    fn owned_local_places(&self) -> impl Iterator<Item = Place> + '_ {
        self.scope_snapshots
            .iter()
            .chain([&self.locals])
            .flat_map(|scope| scope.values())
            .filter(|(_, kind)| *kind == RawKind::OwnedVal)
            .map(|&(place, _)| place)
    }

    /// Whether `var`, the variable `name` is bound to, belongs to an
    /// enclosing scope rather than the current one.
    fn binding_from_enclosing_scope(&self, name: &str, var: Place) -> bool {
        self.scope_snapshots
            .last()
            .and_then(|outer| outer.get(name))
            .is_some_and(|&(outer_var, _)| outer_var == var)
    }

    /// Release the owned registers of an inlined argument, which ends here.
    fn emit_drop_registers(&self, builder: &mut FunctionBuilder<'_>) {
        for idx in self.owned_registers() {
            drop_owned_var(builder, &self.helper_refs, self.registers[idx]);
        }
    }

    /// Release the owned bindings made since `outer` was saved, which go out
    /// of scope here. The bindings `outer` holds stay.
    fn emit_drop_scope_locals(
        &self,
        builder: &mut FunctionBuilder<'_>,
        outer: &AHashMap<String, (Place, RawKind)>,
    ) {
        for (name, &(var, kind)) in &self.locals {
            if kind == RawKind::OwnedVal
                && outer
                    .get(name)
                    .is_none_or(|&(outer_var, _)| outer_var != var)
            {
                drop_owned_var(builder, &self.helper_refs, var);
            }
        }
    }

    /// Jump back for a self tail call in a body that shares its exits, whose
    /// arguments are staged. What this iteration owns is released on the way,
    /// and every place that owns a value starts the next one as null.
    fn emit_repeat(&self, builder: &mut FunctionBuilder<'_>, params: &[(Place, RawKind)]) {
        let mut held = self.held_places();
        held.retain(|place| !params.iter().any(|(param, _)| param == place));
        if let Some(exits) = &self.frame.exits {
            exits.borrow_mut().repeat(builder, &self.helper_refs, &held);
        }
    }

    /// Before a self tail call jumps back, drop what this call made that the
    /// next one doesn't take over: its owned registers and locals, except the
    /// parameters, which the tail call replaces, and the result register of a
    /// flow still open here, which no branch on this path has written. Each
    /// is reset to null, since code on another path may drop it again (a
    /// register or local holds null or a value it owns).
    fn emit_drop_iteration_owned(
        &self,
        builder: &mut FunctionBuilder<'_>,
        active_flows: &[ActiveFlowState],
        param_locals: &[(Place, RawKind)],
    ) -> Result<(), String> {
        let mut open_results = Vec::new();
        for flow in active_flows {
            if let Some(reg) = flow.result_reg {
                open_results.push(self.remap_reg(reg)?);
            }
        }
        let mut seen = AHashSet::new();
        let dropped: Vec<Place> = self
            .owned_registers()
            .filter(|idx| !open_results.contains(idx))
            .map(|idx| self.registers[idx])
            .chain(self.owned_local_places())
            .chain(self.open_accumulators.iter().copied())
            .filter(|&place| {
                !param_locals.iter().any(|&(param, _)| param == place) && seen.insert(place)
            })
            .collect();
        let null = builder.ins().iconst(types::I64, 0);
        for var in dropped {
            drop_owned_var(builder, &self.helper_refs, var);
            var.set(builder, null);
        }
        // Every other register starts the next iteration null too, as it
        // starts a call. One may still hold a pointer it no longer owns: a
        // branch result handed on to its flow's result register, or a baked
        // constant. Code on another path drops a register before writing it
        // wherever a first pass finds it null or owned, so on a later pass it
        // would free that value a second time.
        for (idx, &var) in self.registers.iter().enumerate() {
            let owned_here = self.register_kinds[idx] == Some(RawKind::OwnedVal)
                && !self.compile_time_owned.contains(&idx)
                && !open_results.contains(&idx);
            if !owned_here {
                var.set(builder, null);
            }
        }
        Ok(())
    }

    /// Emit shared instructions that are identical between body and thunk.
    /// Returns `EmitResult::Handled` if the instruction was compiled,
    /// `EmitResult::Unhandled` for caller-specific instructions.
    fn emit_instruction(
        &mut self,
        builder: &mut FunctionBuilder<'_>,
        ip: usize,
        instruction: &Instruction,
        instructions: &[Instruction],
    ) -> Result<EmitResult, String> {
        self.emptied.clear();
        match instruction {
            Instruction::LoadConst { dest, constant } => {
                // A closure made here is a new value each time, which the
                // register owns; every other constant is made once, at
                // compile time, and lives as long as the code.
                let mut made_at_run_time = false;
                let (kind, value) = match self.program.constants.get(*constant as usize) {
                    Some(Constant::Val(Val::Int(n))) => {
                        (RawKind::Int, builder.ins().iconst(types::I64, *n))
                    }
                    Some(Constant::Val(Val::Bool(b))) => (
                        RawKind::Bool,
                        builder.ins().iconst(types::I64, if *b { 1 } else { 0 }),
                    ),
                    Some(Constant::Val(Val::Null)) => {
                        (RawKind::Null, builder.ins().iconst(types::I64, 0))
                    }
                    Some(Constant::Val(Val::Str(s))) => {
                        if let Some(token) = encode_special_string_const(s) {
                            (
                                RawKind::StringConst,
                                builder.ins().iconst(types::I64, token),
                            )
                        } else {
                            (
                                RawKind::OwnedVal,
                                builder
                                    .ins()
                                    .iconst(types::I64, baked_owned_val(Val::Str(s.clone()))),
                            )
                        }
                    }
                    Some(Constant::Val(Val::Dec(d))) => {
                        let slot = builder.create_sized_stack_slot(StackSlotData::new(
                            StackSlotKind::ExplicitSlot,
                            mem::size_of::<D256>() as u32,
                            3,
                        ));
                        let slot_ptr = builder.ins().stack_addr(self.ptr_ty, slot, 0);
                        let const_ptr = builder
                            .ins()
                            .iconst(types::I64, owned_dec_constant(*d) as i64);
                        builder
                            .ins()
                            .call(self.helper_refs.copy_dec, &[const_ptr, slot_ptr]);
                        (RawKind::Dec, slot_ptr)
                    }
                    // A function value, as the interpreter loads it (see
                    // `LoadFunctionRef`).
                    Some(Constant::FunctionRef(s)) => (
                        RawKind::OwnedVal,
                        builder.ins().iconst(
                            types::I64,
                            baked_owned_val(crate::lang::runtime::function_ref::function_ref(
                                s.to_string(),
                            )),
                        ),
                    ),
                    Some(Constant::StringRef(s)) => {
                        if let Some(token) = encode_special_string_const(s) {
                            (
                                RawKind::StringConst,
                                builder.ins().iconst(types::I64, token),
                            )
                        } else {
                            (
                                RawKind::OwnedVal,
                                builder.ins().iconst(
                                    types::I64,
                                    baked_owned_val(Val::Str(s.clone().into())),
                                ),
                            )
                        }
                    }
                    Some(Constant::Val(Val::Box(b)))
                        if b.as_any()
                            .downcast_ref::<crate::lang::bytecode::LambdaInfo>()
                            .is_some() =>
                    {
                        let lambda_info = b
                            .as_any()
                            .downcast_ref::<crate::lang::bytecode::LambdaInfo>()
                            .unwrap()
                            .clone();
                        // A lambda with overloads is never inlined: its
                        // instructions are only its first signature.
                        if lambda_info.overloads.is_none() {
                            self.thunk_registry.insert(*dest, lambda_info.clone());
                        }
                        let base_lambda = builder
                            .ins()
                            .iconst(types::I64, baked_owned_val(Val::Box(b.clone())));

                        let mut capture_names: Vec<cranelift_codegen::ir::Value> = Vec::new();
                        let mut capture_values: Vec<cranelift_codegen::ir::Value> = Vec::new();
                        // Freshly created owned values (promotions and VM
                        // lookups) passed to populate_closure, which only
                        // borrows its arguments; they must be released after
                        // the call or one Arc leaks per lambda creation.
                        let mut capture_temps: Vec<Option<cranelift_codegen::ir::Value>> =
                            Vec::new();
                        for var_name in &lambda_info.capture_vars {
                            let owned = if let Some(&(var, kind)) =
                                self.locals.get(var_name.as_str())
                            {
                                let raw = var.get(builder);
                                if kind == RawKind::OwnedVal {
                                    // The local keeps the value alive across
                                    // the call; the helper clones what it
                                    // keeps, so pass the pointer as-is.
                                    capture_temps.push(None);
                                    raw
                                } else {
                                    let promoted =
                                        promote_to_owned(builder, &self.helper_refs, kind, raw)?;
                                    capture_temps.push(Some(promoted));
                                    promoted
                                }
                            } else {
                                // A name this body binds, but not yet: the
                                // interpreter finds it in this call's frame
                                // when the lambda runs, and compiled code
                                // keeps its locals out of the VM's frames.
                                if body_binds(self.program, instructions, var_name) {
                                    return Err(format!(
                                        "JIT late capture: a lambda reads '{var_name}', which this body binds after creating it"
                                    ));
                                }
                                let name_val =
                                    baked_owned_val(Val::Str(var_name.to_string().into()));
                                let name_ptr = builder.ins().iconst(types::I64, name_val);
                                let call =
                                    builder.ins().call(self.helper_refs.lookup_var, &[name_ptr]);
                                let looked_up = builder.inst_results(call)[0];
                                capture_temps.push(Some(looked_up));
                                looked_up
                            };
                            let name_val = baked_owned_val(Val::Str(var_name.to_string().into()));
                            let name_ptr = builder.ins().iconst(types::I64, name_val);
                            capture_names.push(name_ptr);
                            capture_values.push(owned);
                        }

                        // A lambda that captures nothing and reads nothing
                        // of the frames it is created in is the same value
                        // every time. Any other is made here, with what it
                        // captures and a link to this call's frame.
                        let reads_frame = lambda_reads_definer_frame(
                            self.program,
                            &lambda_info,
                            self.call_scope.local_function,
                            &|name| {
                                if body_binds(self.program, instructions, name) {
                                    Some(DefinerBinding::Local)
                                } else if self.locals.contains_key(name) {
                                    Some(DefinerBinding::InFrame)
                                } else {
                                    None
                                }
                            },
                        )?;
                        if capture_names.is_empty() && !reads_frame {
                            (RawKind::OwnedVal, base_lambda)
                        } else {
                            let n = capture_names.len();
                            // No captures: the helper reads neither array.
                            let slot_bytes = (n.max(1) * 8) as u32;
                            let names_slot = builder.create_sized_stack_slot(StackSlotData::new(
                                StackSlotKind::ExplicitSlot,
                                slot_bytes,
                                3,
                            ));
                            let values_slot = builder.create_sized_stack_slot(StackSlotData::new(
                                StackSlotKind::ExplicitSlot,
                                slot_bytes,
                                3,
                            ));
                            for (i, (name_v, val_v)) in
                                capture_names.iter().zip(capture_values.iter()).enumerate()
                            {
                                builder.ins().stack_store(
                                    types::I64,
                                    *name_v,
                                    names_slot,
                                    (i * 8) as i32,
                                );
                                builder.ins().stack_store(
                                    types::I64,
                                    *val_v,
                                    values_slot,
                                    (i * 8) as i32,
                                );
                            }
                            let names_ptr = builder.ins().stack_addr(self.ptr_ty, names_slot, 0);
                            let values_ptr = builder.ins().stack_addr(self.ptr_ty, values_slot, 0);
                            let count_val = builder.ins().iconst(types::I64, n as i64);
                            let call = builder.ins().call(
                                self.helper_refs.populate_closure,
                                &[base_lambda, names_ptr, values_ptr, count_val],
                            );
                            let captured = builder.inst_results(call)[0];
                            self.drop_owned_temps(builder, &capture_temps);
                            made_at_run_time = true;
                            (RawKind::OwnedVal, captured)
                        }
                    }
                    Some(Constant::Val(v)) => (
                        RawKind::OwnedVal,
                        builder.ins().iconst(types::I64, baked_owned_val(v.clone())),
                    ),
                    other => {
                        return Err(format!(
                            "Unsupported constant in JIT: {:?}",
                            other.map(std::mem::discriminant)
                        ));
                    }
                };
                if kind == RawKind::OwnedVal && !made_at_run_time {
                    self.define_baked(builder, *dest, value)?;
                } else {
                    self.define_register(builder, *dest, kind, value)?;
                }
                self.jump_to_next(builder, ip)?;
                Ok(EmitResult::Handled)
            }
            Instruction::LoadVar { dest, var_name } => {
                let name = constant_string(self.program, *var_name)?;
                if let Some(&(var, kind)) = self.locals.get(name) {
                    let mut value = var.get(builder);
                    if kind == RawKind::OwnedVal {
                        use crate::lang::moves::flag;
                        let takes_field =
                            self.move_flags(ip) & self.move_flags(ip + 1) & flag::FIELD != 0;
                        if self.move_flags(ip) & (flag::VAR | flag::REBOUND) != 0 || takes_field {
                            // The binding's last read, or the last before it
                            // is stored again: the register takes its handle,
                            // and the binding holds nothing after. Or the
                            // read of a part the next instruction takes out,
                            // which hands the rest back (`hand_back`).
                            let zero = builder.ins().iconst(types::I64, 0);
                            var.set(builder, zero);
                        } else {
                            value = clone_owned_raw(builder, &self.helper_refs, value);
                        }
                    }
                    self.define_register(builder, *dest, kind, value)?;
                    self.jump_to_next(builder, ip)?;
                } else {
                    let name_val = baked_owned_val(Val::Str(name.to_string().into()));
                    let name_raw = builder.ins().iconst(types::I64, name_val);
                    // Strict lookup: the interpreter halts when LoadVar cannot
                    // resolve the name, so the compiled tier must too.
                    let call = builder
                        .ins()
                        .call(self.helper_refs.lookup_var_required, &[name_raw]);
                    let result = builder.inst_results(call)[0];
                    let halt_block = emit_halt_check(builder, result);
                    self.define_register(builder, *dest, RawKind::OwnedVal, result)?;
                    self.jump_to_next(builder, ip)?;
                    self.emit_halt_return(builder, halt_block);
                }
                Ok(EmitResult::Handled)
            }
            Instruction::LoadFunctionRef {
                dest,
                function_name,
            } => {
                // The same value the interpreter loads: a FunctionRef, so a
                // function compares equal however the tier that made it.
                let name = constant_string(self.program, *function_name)?;
                let val = baked_owned_val(crate::lang::runtime::function_ref::function_ref(
                    name.to_string(),
                ));
                let value = builder.ins().iconst(types::I64, val);
                self.define_baked(builder, *dest, value)?;
                self.jump_to_next(builder, ip)?;
                Ok(EmitResult::Handled)
            }
            Instruction::StoreVar { var_name, value } => {
                let name = constant_string(self.program, *var_name)?.to_string();
                // A function or type declared in a branch, an arm or a block
                // is bound in the call's frame and outlives that scope. Here
                // its binding ends with the scope, which is the same thing
                // only while nothing outside the scope names it.
                if !self.scope_snapshots.is_empty()
                    && crate::lang::compiler::local_names::is_local_name(&name)
                    && (!self.function_body
                        || named_outside_scope(self.program, instructions, ip, &name))
                {
                    return Err(format!(
                        "JIT scoped local declaration '{name}' lives in call frame"
                    ));
                }
                let kind = self.register_kind(*value)?;
                let mut raw = self.reg_value(builder, *value)?;
                if kind == RawKind::OwnedVal {
                    if self.move_flags(ip) & crate::lang::moves::flag::FIRST != 0
                        && self.owns_register(*value)
                    {
                        // The register is dead after this: the binding takes
                        // its handle. A second one would make the next write
                        // to a collection it holds copy it.
                        self.clear_register(builder, *value)?;
                    } else {
                        raw = clone_owned_raw(builder, &self.helper_refs, raw);
                    }
                }
                let rebound = self
                    .locals
                    .get(&name)
                    .copied()
                    .filter(|&(var, _)| !self.binding_from_enclosing_scope(&name, var));
                if let Some((var, RawKind::OwnedVal)) = rebound {
                    drop_owned_var(builder, &self.helper_refs, var);
                }
                match rebound {
                    // Rebinding a name of this scope replaces its value.
                    Some((var, existing_kind)) if existing_kind == kind => {
                        var.set(builder, raw);
                    }
                    // A new name, or one an enclosing scope binds: a binding
                    // in a branch, an arm or a block gets a variable of its
                    // own, as the interpreter binds it in the inner scope,
                    // so the outer value is back once the scope ends. So does
                    // a value of another kind, such as a call's owned result
                    // bound over an Int: only reads after this one see it, and
                    // they run after it.
                    _ => {
                        // Null, since a self tail call releases a parameter's
                        // own variable whatever its name is bound to.
                        if let Some((var, RawKind::OwnedVal)) = rebound {
                            let null = builder.ins().iconst(types::I64, 0);
                            var.set(builder, null);
                        }
                        let var = self.frame.place(builder);
                        var.set(builder, raw);
                        if kind == RawKind::OwnedVal {
                            self.frame.owns(var);
                        }
                        self.locals.insert(name, (var, kind));
                    }
                }
                self.jump_to_next(builder, ip)?;
                Ok(EmitResult::Handled)
            }
            Instruction::Move { dest, src } => {
                if let Some(thunk) = self.thunk_registry.get(src).cloned() {
                    self.thunk_registry.insert(*dest, thunk);
                }
                let kind = self.register_kind(*src)?;
                let mut value = self.reg_value(builder, *src)?;
                if kind == RawKind::OwnedVal {
                    if self.move_flags(ip) & crate::lang::moves::flag::FIRST != 0
                        && src != dest
                        && self.owns_register(*src)
                    {
                        // `src` is dead after this: hand its handle on.
                        self.clear_register(builder, *src)?;
                    } else {
                        value = clone_owned_raw(builder, &self.helper_refs, value);
                    }
                }
                self.define_register(builder, *dest, kind, value)?;
                self.jump_to_next(builder, ip)?;
                Ok(EmitResult::Handled)
            }
            Instruction::Add { dest, left, right } => {
                let err_use = self.numeric_err_use(instructions, ip, *dest);
                let (kind, value, exits) = numeric_binop(
                    builder,
                    self.ptr_ty,
                    self.helper_refs.add_numeric,
                    &self.helper_refs,
                    BINOP_ADD,
                    &self.remap,
                    &self.registers,
                    &self.register_kinds,
                    *left,
                    *right,
                    err_use,
                )?;
                self.define_register(builder, *dest, kind, value)?;
                self.jump_to_next(builder, ip)?;
                self.finish_numeric_exits(builder, exits);
                Ok(EmitResult::Handled)
            }
            Instruction::Sub { dest, left, right } => {
                let err_use = self.numeric_err_use(instructions, ip, *dest);
                let (kind, value, exits) = numeric_binop(
                    builder,
                    self.ptr_ty,
                    self.helper_refs.sub_numeric,
                    &self.helper_refs,
                    BINOP_SUB,
                    &self.remap,
                    &self.registers,
                    &self.register_kinds,
                    *left,
                    *right,
                    err_use,
                )?;
                self.define_register(builder, *dest, kind, value)?;
                self.jump_to_next(builder, ip)?;
                self.finish_numeric_exits(builder, exits);
                Ok(EmitResult::Handled)
            }
            Instruction::Mul { dest, left, right } => {
                let err_use = self.numeric_err_use(instructions, ip, *dest);
                let (kind, value, exits) = numeric_binop(
                    builder,
                    self.ptr_ty,
                    self.helper_refs.mul_numeric,
                    &self.helper_refs,
                    BINOP_MUL,
                    &self.remap,
                    &self.registers,
                    &self.register_kinds,
                    *left,
                    *right,
                    err_use,
                )?;
                self.define_register(builder, *dest, kind, value)?;
                self.jump_to_next(builder, ip)?;
                self.finish_numeric_exits(builder, exits);
                Ok(EmitResult::Handled)
            }
            // The compiler emits `Eq` for a match arm's test, which compares
            // the subject as it is (a call to `eq` consumes its arguments).
            Instruction::Eq { dest, left, right } => {
                let value = value_eq(
                    builder,
                    self.helper_refs.eq_value,
                    &self.remap,
                    &self.registers,
                    &self.register_kinds,
                    *left,
                    *right,
                )?;
                self.define_register(builder, *dest, RawKind::Bool, value)?;
                self.jump_to_next(builder, ip)?;
                Ok(EmitResult::Handled)
            }
            Instruction::Gt { dest, left, right } => {
                let (kind, value, halt_block) = numeric_compare(
                    builder,
                    self.helper_refs.gt_numeric,
                    &self.helper_refs,
                    1,
                    &self.remap,
                    &self.registers,
                    &self.register_kinds,
                    *left,
                    *right,
                    cranelift_codegen::ir::condcodes::IntCC::SignedGreaterThan,
                )?;
                self.define_register(builder, *dest, kind, value)?;
                self.jump_to_next(builder, ip)?;
                if let Some(halt_block) = halt_block {
                    self.emit_halt_return(builder, halt_block);
                }
                Ok(EmitResult::Handled)
            }
            Instruction::Lt { dest, left, right } => {
                let (kind, value, halt_block) = numeric_compare(
                    builder,
                    self.helper_refs.lt_numeric,
                    &self.helper_refs,
                    0,
                    &self.remap,
                    &self.registers,
                    &self.register_kinds,
                    *left,
                    *right,
                    cranelift_codegen::ir::condcodes::IntCC::SignedLessThan,
                )?;
                self.define_register(builder, *dest, kind, value)?;
                self.jump_to_next(builder, ip)?;
                if let Some(halt_block) = halt_block {
                    self.emit_halt_return(builder, halt_block);
                }
                Ok(EmitResult::Handled)
            }
            Instruction::GetTypePath { dest, value } => {
                let source_kind = self.register_kind(*value)?;
                if let Ok(token) = raw_type_token(source_kind) {
                    let raw = builder.ins().iconst(types::I64, token);
                    self.define_register(builder, *dest, RawKind::TypeTag, raw)?;
                } else {
                    let val_raw = self.reg_value(builder, *value)?;
                    let call = builder
                        .ins()
                        .call(self.helper_refs.get_type_path, &[val_raw]);
                    let result = builder.inst_results(call)[0];
                    self.define_register(builder, *dest, RawKind::OwnedVal, result)?;
                }
                self.jump_to_next(builder, ip)?;
                Ok(EmitResult::Handled)
            }
            Instruction::IsType {
                dest,
                value,
                type_path,
            } => {
                let value_kind = self.register_kind(*value)?;
                let type_kind = self.register_kind(*type_path)?;
                if matches!(type_kind, RawKind::StringConst | RawKind::TypeTag)
                    && matches!(
                        value_kind,
                        RawKind::Int | RawKind::Bool | RawKind::Dec | RawKind::Null
                    )
                {
                    if let Ok(token) = raw_type_token(value_kind) {
                        let actual = builder.ins().iconst(types::I64, token);
                        let expected = self.reg_value(builder, *type_path)?;
                        let cmp = builder.ins().icmp(
                            cranelift_codegen::ir::condcodes::IntCC::Equal,
                            actual,
                            expected,
                        );
                        let one = builder.ins().iconst(types::I64, 1);
                        let zero_val = builder.ins().iconst(types::I64, 0);
                        let raw = builder.ins().select(cmp, one, zero_val);
                        self.define_register(builder, *dest, RawKind::Bool, raw)?;
                    } else {
                        let zero_val = builder.ins().iconst(types::I64, 0);
                        self.define_register(builder, *dest, RawKind::Bool, zero_val)?;
                    }
                } else {
                    let (val_owned, val_temp) = self.owned_operand(builder, *value)?;
                    let (type_owned, type_temp) = self.owned_operand(builder, *type_path)?;
                    let call = builder
                        .ins()
                        .call(self.helper_refs.is_type_check, &[val_owned, type_owned]);
                    let result = builder.inst_results(call)[0];
                    self.drop_owned_temps(builder, &[val_temp, type_temp]);
                    // The halt exit releases `dest` as it holds now, before
                    // the Bool takes it.
                    self.emit_halt_exit_before_redefining(builder, result);
                    self.define_register(builder, *dest, RawKind::Bool, result)?;
                    self.jump_to_next(builder, ip)?;
                    return Ok(EmitResult::Handled);
                }
                self.jump_to_next(builder, ip)?;
                Ok(EmitResult::Handled)
            }
            Instruction::StrEndsWith {
                dest,
                string,
                suffix,
            } => {
                let string_kind = self.register_kind(*string)?;
                let suffix_kind = self.register_kind(*suffix)?;
                if matches!(
                    string_kind,
                    RawKind::OwnedVal | RawKind::TypeTag | RawKind::StringConst
                ) || matches!(
                    suffix_kind,
                    RawKind::OwnedVal | RawKind::TypeTag | RawKind::StringConst
                ) {
                    let (str_owned, str_temp) = self.owned_operand(builder, *string)?;
                    let (suffix_owned, suffix_temp) = self.owned_operand(builder, *suffix)?;
                    let call = builder
                        .ins()
                        .call(self.helper_refs.str_ends_with, &[str_owned, suffix_owned]);
                    let result = builder.inst_results(call)[0];
                    self.drop_owned_temps(builder, &[str_temp, suffix_temp]);
                    self.define_register(builder, *dest, RawKind::Bool, result)?;
                } else {
                    return Err(format!(
                        "JIT StrEndsWith unsupported operand kinds: {:?}, {:?}",
                        string_kind, suffix_kind
                    ));
                }
                self.jump_to_next(builder, ip)?;
                Ok(EmitResult::Handled)
            }
            Instruction::Jump { offset } => {
                let target = jump_target(&self.blocks, *offset)?;
                builder.ins().jump(target, &[]);
                Ok(EmitResult::Handled)
            }
            Instruction::JumpIf { condition, offset } => {
                let cond = truthy_value(
                    builder,
                    &self.helper_refs,
                    &self.remap,
                    &self.registers,
                    &self.register_kinds,
                    *condition,
                )?;
                let target = jump_target(&self.blocks, *offset)?;
                let next = next_block(&self.blocks, ip)?;
                builder.ins().brif(cond, target, &[], next, &[]);
                Ok(EmitResult::Handled)
            }
            Instruction::JumpIfNot { condition, offset } => {
                let cond = truthy_value(
                    builder,
                    &self.helper_refs,
                    &self.remap,
                    &self.registers,
                    &self.register_kinds,
                    *condition,
                )?;
                let target = jump_target(&self.blocks, *offset)?;
                let next = next_block(&self.blocks, ip)?;
                builder.ins().brif(cond, next, &[], target, &[]);
                Ok(EmitResult::Handled)
            }
            Instruction::EnterScope { .. } => {
                self.scope_snapshots.push(self.locals.clone());
                self.jump_to_next(builder, ip)?;
                Ok(EmitResult::Handled)
            }
            Instruction::ExitScope => {
                let outer = self
                    .scope_snapshots
                    .pop()
                    .ok_or_else(|| "JIT ExitScope without matching EnterScope".to_string())?;
                self.emit_drop_scope_locals(builder, &outer);
                self.locals = outer;
                self.jump_to_next(builder, ip)?;
                Ok(EmitResult::Handled)
            }
            Instruction::Call {
                dest,
                function: fn_reg,
                args_start,
                args_count,
            } => {
                self.emit_call(
                    builder,
                    ip,
                    *dest,
                    *fn_reg,
                    *args_start,
                    *args_count,
                    instructions,
                )?;
                Ok(EmitResult::Handled)
            }
            Instruction::CallUserFunction {
                dest,
                function_id: called_function_id,
                args_start,
                args_count,
            } => {
                if self.emit_call_user_function(
                    builder,
                    ip,
                    *dest,
                    *called_function_id,
                    *args_start,
                    *args_count,
                    instructions,
                )? {
                    Ok(EmitResult::Handled)
                } else {
                    Ok(EmitResult::Unhandled)
                }
            }
            Instruction::MakeVec {
                dest,
                elements_start,
                count,
            } => {
                let count_usize = *count as usize;
                let slot = builder.create_sized_stack_slot(StackSlotData::new(
                    StackSlotKind::ExplicitSlot,
                    (count_usize * 2 * 8) as u32,
                    3,
                ));
                // Elements nothing reads again go into the Vec as they are,
                // so a collection among them stays held by one value.
                let range_dead = self.move_flags(ip) & crate::lang::moves::flag::RANGE != 0;
                let mut taken = Vec::new();
                for i in 0..count_usize {
                    let reg = elements_start + i as u32;
                    let (mut tag, raw) = encode_helper_val_operand(
                        builder,
                        &self.remap,
                        &self.registers,
                        &self.register_kinds,
                        reg,
                    )?;
                    if range_dead && self.owns_register(reg) {
                        tag = builder.ins().iconst(types::I64, HELPER_VAL_KIND_OWNED_TAKE);
                        taken.push(reg);
                    }
                    builder
                        .ins()
                        .stack_store(types::I64, tag, slot, (i * 2 * 8) as i32);
                    builder
                        .ins()
                        .stack_store(types::I64, raw, slot, (i * 2 * 8 + 8) as i32);
                }
                let args_ptr = builder.ins().stack_addr(self.ptr_ty, slot, 0);
                let count_val = builder.ins().iconst(types::I64, count_usize as i64);
                let call = builder
                    .ins()
                    .call(self.helper_refs.make_vec, &[args_ptr, count_val]);
                let result = builder.inst_results(call)[0];
                for reg in taken {
                    self.clear_register(builder, reg)?;
                }
                self.define_register(builder, *dest, RawKind::OwnedVal, result)?;
                self.jump_to_next(builder, ip)?;
                Ok(EmitResult::Handled)
            }
            Instruction::MakeMap {
                dest,
                entries_start,
                count,
            } => {
                let slots = 2 * *count as usize;
                let slot = builder.create_sized_stack_slot(StackSlotData::new(
                    StackSlotKind::ExplicitSlot,
                    (slots.max(1) * 2 * 8) as u32,
                    3,
                ));
                // Keys and values nothing reads again go into the map as
                // they are, as `MakeVec` takes its elements.
                let range_dead = self.move_flags(ip) & crate::lang::moves::flag::RANGE != 0;
                let mut taken = Vec::new();
                for i in 0..slots {
                    let reg = entries_start + i as u32;
                    let (mut tag, raw) = encode_helper_val_operand(
                        builder,
                        &self.remap,
                        &self.registers,
                        &self.register_kinds,
                        reg,
                    )?;
                    if range_dead && self.owns_register(reg) {
                        tag = builder.ins().iconst(types::I64, HELPER_VAL_KIND_OWNED_TAKE);
                        taken.push(reg);
                    }
                    builder
                        .ins()
                        .stack_store(types::I64, tag, slot, (i * 2 * 8) as i32);
                    builder
                        .ins()
                        .stack_store(types::I64, raw, slot, (i * 2 * 8 + 8) as i32);
                }
                let args_ptr = builder.ins().stack_addr(self.ptr_ty, slot, 0);
                let count_val = builder.ins().iconst(types::I64, i64::from(*count));
                let call = builder
                    .ins()
                    .call(self.helper_refs.make_map, &[args_ptr, count_val]);
                let result = builder.inst_results(call)[0];
                for reg in taken {
                    self.clear_register(builder, reg)?;
                }
                let halt_block = emit_halt_check(builder, result);
                self.define_register(builder, *dest, RawKind::OwnedVal, result)?;
                self.jump_to_next(builder, ip)?;
                self.emit_halt_return(builder, halt_block);
                Ok(EmitResult::Handled)
            }
            Instruction::CallLibBuiltin {
                dest,
                function,
                args,
            } => {
                let fn_kind = register_kind(&self.remap, &self.register_kinds, *function)?;
                let fn_raw = self.registers[remap_reg(&self.remap, *function)?].get(builder);
                let fn_val = if fn_kind == RawKind::OwnedVal {
                    fn_raw
                } else {
                    let (tag, raw) = encode_helper_val_operand(
                        builder,
                        &self.remap,
                        &self.registers,
                        &self.register_kinds,
                        *function,
                    )?;
                    let slot = builder.create_sized_stack_slot(StackSlotData::new(
                        StackSlotKind::ExplicitSlot,
                        16,
                        3,
                    ));
                    builder.ins().stack_store(types::I64, tag, slot, 0);
                    builder.ins().stack_store(types::I64, raw, slot, 8);
                    let ptr = builder.ins().stack_addr(self.ptr_ty, slot, 0);
                    let one = builder.ins().iconst(types::I64, 1);
                    let call = builder.ins().call(self.helper_refs.make_vec, &[ptr, one]);
                    builder.inst_results(call)[0]
                };
                // A freshly built fn vec is a temporary; call_lib only borrows
                // it, so it must be released after the call.
                let fn_temp = (fn_kind != RawKind::OwnedVal).then_some(fn_val);
                let args_raw = self.registers[remap_reg(&self.remap, *args)?].get(builder);
                // An argument Vec nothing reads again goes to the callee, so
                // a writer among the natives can write its collection in place.
                let give_args = self.move_flags(ip) & crate::lang::moves::flag::SECOND != 0
                    && args != function
                    && self.owns_register(*args);
                let helper = if give_args {
                    self.helper_refs.call_lib_take
                } else {
                    self.helper_refs.call_lib
                };
                let call = builder.ins().call(helper, &[fn_val, args_raw]);
                let result = builder.inst_results(call)[0];
                if give_args {
                    self.clear_register(builder, *args)?;
                }
                self.drop_owned_temps(builder, &[fn_temp]);
                let halt_block = emit_halt_check(builder, result);
                self.define_register(builder, *dest, RawKind::OwnedVal, result)?;
                self.jump_to_next(builder, ip)?;
                self.emit_halt_return(builder, halt_block);
                Ok(EmitResult::Handled)
            }
            Instruction::DotAccess {
                dest,
                object,
                property,
            } => {
                let (obj_val, obj_temp) = self.owned_operand(builder, *object)?;
                let prop_val = baked_owned_val(constant_property(self.program, *property)?);
                let prop_const = builder.ins().iconst(types::I64, prop_val);
                let take = self.takes_part(builder, ip, *object);
                let call = builder
                    .ins()
                    .call(self.helper_refs.dot_access, &[obj_val, prop_const, take]);
                let result = builder.inst_results(call)[0];
                let halt_block = emit_halt_check(builder, result);
                self.drop_owned_temps(builder, &[obj_temp]);
                self.hand_back(builder, ip, *object, instructions)?;
                self.define_register(builder, *dest, RawKind::OwnedVal, result)?;
                self.jump_to_next(builder, ip)?;
                self.emit_halt_return(builder, halt_block);
                Ok(EmitResult::Handled)
            }
            Instruction::MergeMaps { dest, source } => {
                let (src_val, src_temp) = self.owned_operand(builder, *source)?;
                let target = self.give_operand(builder, *dest)?;
                let call = builder
                    .ins()
                    .call(self.helper_refs.merge_maps, &[target, src_val]);
                let result = builder.inst_results(call)[0];
                self.drop_owned_temps(builder, &[src_temp]);
                self.emit_halt_exit_before_redefining(builder, result);
                self.define_register(builder, *dest, RawKind::OwnedVal, result)?;
                self.jump_to_next(builder, ip)?;
                Ok(EmitResult::Handled)
            }
            Instruction::TemplateInterpolate {
                dest,
                parts_start,
                parts_count,
            } => {
                let count = *parts_count as usize;
                let slot = builder.create_sized_stack_slot(StackSlotData::new(
                    StackSlotKind::ExplicitSlot,
                    (count * 2 * 8) as u32,
                    3,
                ));
                // Parts nothing reads again are given up, so that a long text
                // the template starts with is appended to where it is.
                let range_dead = self.move_flags(ip) & crate::lang::moves::flag::RANGE != 0;
                let mut taken = Vec::new();
                for i in 0..count {
                    let reg = parts_start + i as u32;
                    let (mut tag, raw) = encode_helper_val_operand(
                        builder,
                        &self.remap,
                        &self.registers,
                        &self.register_kinds,
                        reg,
                    )?;
                    if range_dead && self.owns_register(reg) {
                        tag = builder.ins().iconst(types::I64, HELPER_VAL_KIND_OWNED_TAKE);
                        taken.push(reg);
                    }
                    builder
                        .ins()
                        .stack_store(types::I64, tag, slot, (i * 2 * 8) as i32);
                    builder
                        .ins()
                        .stack_store(types::I64, raw, slot, (i * 2 * 8 + 8) as i32);
                }
                let parts_ptr = builder.ins().stack_addr(self.ptr_ty, slot, 0);
                let count_val = builder.ins().iconst(types::I64, count as i64);
                let call = builder.ins().call(
                    self.helper_refs.template_interpolate,
                    &[parts_ptr, count_val],
                );
                let result = builder.inst_results(call)[0];
                for reg in taken {
                    self.clear_register(builder, reg)?;
                }
                // An Err part halts, as in the interpreter.
                let halt_block = emit_halt_check(builder, result);
                self.define_register(builder, *dest, RawKind::OwnedVal, result)?;
                self.jump_to_next(builder, ip)?;
                self.emit_halt_return(builder, halt_block);
                Ok(EmitResult::Handled)
            }
            Instruction::ExtractInnerVal { dest, src } => {
                let (src_val, src_temp) = self.owned_operand(builder, *src)?;
                let call = builder
                    .ins()
                    .call(self.helper_refs.extract_inner_val, &[src_val]);
                let result = builder.inst_results(call)[0];
                self.drop_owned_temps(builder, &[src_temp]);
                self.define_register(builder, *dest, RawKind::OwnedVal, result)?;
                self.jump_to_next(builder, ip)?;
                Ok(EmitResult::Handled)
            }
            Instruction::ConsumeResult { dest, value } => {
                let kind = self.register_kind(*value)?;
                if kind != RawKind::OwnedVal {
                    // A raw value is never a Result.
                    let raw = self.reg_value(builder, *value)?;
                    self.define_register(builder, *dest, kind, raw)?;
                    self.jump_to_next(builder, ip)?;
                    return Ok(EmitResult::Handled);
                }
                let (val_ptr, val_temp) = self.owned_operand(builder, *value)?;
                let call = builder
                    .ins()
                    .call(self.helper_refs.consume_subject, &[val_ptr]);
                let result = builder.inst_results(call)[0];
                let halt_block = emit_halt_check(builder, result);
                self.drop_owned_temps(builder, &[val_temp]);
                self.define_register(builder, *dest, RawKind::OwnedVal, result)?;
                self.jump_to_next(builder, ip)?;
                self.emit_halt_return(builder, halt_block);
                Ok(EmitResult::Handled)
            }
            Instruction::EnsureResult { dest, value } => {
                let (val_ptr, val_temp) = self.owned_operand(builder, *value)?;
                let call = builder
                    .ins()
                    .call(self.helper_refs.ensure_result, &[val_ptr]);
                let result = builder.inst_results(call)[0];
                let halt_block = emit_halt_check(builder, result);
                self.drop_owned_temps(builder, &[val_temp]);
                self.define_register(builder, *dest, RawKind::OwnedVal, result)?;
                self.jump_to_next(builder, ip)?;
                self.emit_halt_return(builder, halt_block);
                Ok(EmitResult::Handled)
            }
            Instruction::SetElement {
                collection,
                index,
                value,
            } => {
                let (idx_val, idx_temp) = self.owned_operand(builder, *index)?;
                let (val_owned, val_temp) = self.owned_operand(builder, *value)?;
                let target = self.give_operand(builder, *collection)?;
                let call = builder
                    .ins()
                    .call(self.helper_refs.set_element, &[target, idx_val, val_owned]);
                let result = builder.inst_results(call)[0];
                self.drop_owned_temps(builder, &[idx_temp, val_temp]);
                self.define_register(builder, *collection, RawKind::OwnedVal, result)?;
                self.jump_to_next(builder, ip)?;
                Ok(EmitResult::Handled)
            }
            Instruction::ConstructTyped {
                dest,
                src,
                type_info,
            } => {
                let (src_val, src_temp) = self.owned_operand(builder, *src)?;
                let type_info_val = match self.program.constants.get(*type_info as usize) {
                    Some(Constant::Val(v)) => baked_owned_val(v.clone()),
                    _ => {
                        return Err(format!(
                            "ConstructTyped: invalid type_info constant {}",
                            type_info
                        ));
                    }
                };
                let type_info_raw = builder.ins().iconst(types::I64, type_info_val);
                let call = builder
                    .ins()
                    .call(self.helper_refs.construct_typed, &[src_val, type_info_raw]);
                let result = builder.inst_results(call)[0];
                self.drop_owned_temps(builder, &[src_temp]);
                self.emit_halt_exit_before_redefining(builder, result);
                self.define_register(builder, *dest, RawKind::OwnedVal, result)?;
                self.jump_to_next(builder, ip)?;
                Ok(EmitResult::Handled)
            }
            Instruction::RegisterLocalType { .. }
            | Instruction::RegisterLocalImplementation { .. } => {
                self.jump_to_next(builder, ip)?;
                Ok(EmitResult::Handled)
            }
            Instruction::LoadVarOrDefault {
                dest,
                var_name,
                default_value,
            } => {
                let name = constant_string(self.program, *var_name)?;
                if let Some(&(var, kind)) = self.locals.get(name) {
                    let mut value = var.get(builder);
                    if kind == RawKind::OwnedVal {
                        if self.move_flags(ip) & crate::lang::moves::flag::REBOUND != 0 {
                            let zero = builder.ins().iconst(types::I64, 0);
                            var.set(builder, zero);
                        } else {
                            value = clone_owned_raw(builder, &self.helper_refs, value);
                        }
                    }
                    self.define_register(builder, *dest, kind, value)?;
                } else {
                    let name_val = baked_owned_val(Val::Str(name.to_string().into()));
                    let name_raw = builder.ins().iconst(types::I64, name_val);
                    let call = builder
                        .ins()
                        .call(self.helper_refs.lookup_var_or_default, &[name_raw]);
                    let resolved = builder.inst_results(call)[0];
                    let is_found = builder.ins().icmp_imm_s(
                        cranelift_codegen::ir::condcodes::IntCC::NotEqual,
                        resolved,
                        0,
                    );
                    let default_val = match self.program.constants.get(*default_value as usize) {
                        Some(Constant::Val(v)) => baked_owned_val(v.clone()),
                        _ => baked_owned_val(Val::Null),
                    };
                    let default_raw = builder.ins().iconst(types::I64, default_val);
                    // The register owns what it gets: the value found, or a
                    // reference of its own to the default.
                    let none = builder.ins().iconst(types::I64, 0);
                    let fallback = builder.ins().select(is_found, none, default_raw);
                    let fallback = clone_owned_raw(builder, &self.helper_refs, fallback);
                    let result = builder.ins().bor(resolved, fallback);
                    self.define_register(builder, *dest, RawKind::OwnedVal, result)?;
                }
                self.jump_to_next(builder, ip)?;
                Ok(EmitResult::Handled)
            }
            Instruction::LoadTypeRef { dest, type_ref } => {
                // The same values the interpreter's `load_constant` makes: a
                // variant type such as `OnErr` is a boxed TypeRef, so that
                // `OnErr.Preserve` reads a variant rather than Null.
                let val = match self.program.constants.get(*type_ref as usize) {
                    Some(Constant::Val(v)) => baked_owned_val(v.clone()),
                    Some(Constant::VariantTypeRef(type_ref)) => {
                        baked_owned_val(Val::Box(Box::new(type_ref.clone())))
                    }
                    Some(Constant::TypeRef(name)) => baked_owned_val(Val::from(name.clone())),
                    _ => baked_owned_val(Val::Null),
                };
                let value = builder.ins().iconst(types::I64, val);
                self.define_baked(builder, *dest, value)?;
                self.jump_to_next(builder, ip)?;
                Ok(EmitResult::Handled)
            }
            Instruction::DotAccessOrDefault {
                dest,
                object,
                property,
                default_value,
            } => {
                let (obj_ptr, obj_temp) = self.owned_operand(builder, *object)?;
                let prop_val = baked_owned_val(constant_property(self.program, *property)?);
                let prop_ptr = builder.ins().iconst(types::I64, prop_val);
                let default_val = match self.program.constants.get(*default_value as usize) {
                    Some(Constant::Val(value)) => value.clone(),
                    _ => {
                        return Err(format!(
                            "Expected value constant c{} for deep-path default",
                            default_value
                        ));
                    }
                };
                let default_ptr = builder
                    .ins()
                    .iconst(types::I64, baked_owned_val(default_val));
                let take = self.takes_part(builder, ip, *object);
                let call = builder.ins().call(
                    self.helper_refs.dot_access_or_default,
                    &[obj_ptr, prop_ptr, default_ptr, take],
                );
                let result = builder.inst_results(call)[0];
                self.drop_owned_temps(builder, &[obj_temp]);
                let halt_block = emit_halt_check(builder, result);
                self.define_register(builder, *dest, RawKind::OwnedVal, result)?;
                self.jump_to_next(builder, ip)?;
                self.emit_halt_return(builder, halt_block);
                Ok(EmitResult::Handled)
            }
            Instruction::VecAppend { vec, value } => {
                let vec_idx = self.remap_reg(*vec)?;
                let (val_ptr, val_temp) = self.owned_operand(builder, *value)?;
                let target = self.give_operand(builder, *vec)?;
                let call = builder
                    .ins()
                    .call(self.helper_refs.vec_append, &[target, val_ptr]);
                let result = builder.inst_results(call)[0];
                self.drop_owned_temps(builder, &[val_temp]);
                let halt_block = emit_halt_check(builder, result);
                self.define_register(builder, *vec, RawKind::OwnedVal, result)?;
                self.jump_to_next(builder, ip)?;
                self.emit_halt_return_excluding(builder, halt_block, &[vec_idx]);
                Ok(EmitResult::Handled)
            }
            Instruction::CallLambda {
                dest,
                lambda,
                args_start,
                args_count,
            } => {
                self.emit_call(
                    builder,
                    ip,
                    *dest,
                    *lambda,
                    *args_start,
                    *args_count,
                    instructions,
                )?;
                Ok(EmitResult::Handled)
            }
            Instruction::Pipe { .. } => Ok(EmitResult::Unhandled),
            Instruction::BeginErrorCapture => {
                self.error_capture_active = true;
                self.jump_to_next(builder, ip)?;
                Ok(EmitResult::Handled)
            }
            Instruction::EndErrorCapture => {
                self.error_capture_active = false;
                self.jump_to_next(builder, ip)?;
                Ok(EmitResult::Handled)
            }
            Instruction::WrapOk { dest, src } => {
                let (src_ptr, src_temp) = self.owned_operand(builder, *src)?;
                let ok_key = baked_owned_val(Val::Str("ok".into()));
                let key_ptr = builder.ins().iconst(types::I64, ok_key);
                let empty_map = baked_owned_val(Val::map(ValIndexMap::default()));
                let map_ptr = builder.ins().iconst(types::I64, empty_map);
                let map_ptr = clone_owned_raw(builder, &self.helper_refs, map_ptr);
                let call = builder
                    .ins()
                    .call(self.helper_refs.set_element, &[map_ptr, key_ptr, src_ptr]);
                let result = builder.inst_results(call)[0];
                self.drop_owned_temps(builder, &[src_temp]);
                self.define_register(builder, *dest, RawKind::OwnedVal, result)?;
                self.jump_to_next(builder, ip)?;
                Ok(EmitResult::Handled)
            }
            Instruction::CallWithSpread {
                dest,
                function,
                args_start,
                args_count,
                spread_mask,
            } => {
                let (fn_ptr, fn_temp) = self.owned_operand(builder, *function)?;
                let count = usize::from(*args_count);
                let pairs_slot = builder.create_sized_stack_slot(StackSlotData::new(
                    StackSlotKind::ExplicitSlot,
                    (count * 2 * 8) as u32,
                    3,
                ));
                // Arguments nothing reads after the call go to the callee as
                // they are (see `emit_vm_callback_with`).
                let range_dead = self.move_flags(ip) & crate::lang::moves::flag::RANGE != 0;
                let mut taken = Vec::new();
                for i in 0..count {
                    let reg = *args_start + i as u32;
                    let kind = self.register_kind(reg)?;
                    let raw = self.reg_value(builder, reg)?;
                    let (eff_kind, eff_raw) = normalize_for_trampoline(builder, kind, raw);
                    let give = range_dead
                        && kind == RawKind::OwnedVal
                        && eff_kind == RawKind::OwnedVal
                        && self.owns_register(reg);
                    if give {
                        taken.push(reg);
                    }
                    let kind_val = builder.ins().iconst(
                        types::I64,
                        if give {
                            HELPER_VAL_KIND_OWNED_TAKE
                        } else {
                            helper_value_kind(eff_kind)
                        },
                    );
                    builder
                        .ins()
                        .stack_store(types::I64, kind_val, pairs_slot, (i * 2 * 8) as i32);
                    // Borrow convention, for the arguments not given up: the
                    // trampoline clones what it needs and the source register
                    // keeps the value alive across the call, so no extra
                    // refcount is taken here (cloning leaked one count per
                    // call).
                    builder.ins().stack_store(
                        types::I64,
                        eff_raw,
                        pairs_slot,
                        (i * 2 * 8 + 8) as i32,
                    );
                }
                let args_buf = builder.ins().stack_addr(self.ptr_ty, pairs_slot, 0);
                let count_val = builder.ins().iconst(types::I64, count as i64);
                let mask_val = builder.ins().iconst(types::I64, *spread_mask as i64);
                let call = builder.ins().call(
                    self.helper_refs.call_with_spread,
                    &[fn_ptr, args_buf, count_val, mask_val],
                );
                let result = builder.inst_results(call)[0];
                for reg in taken {
                    self.clear_register(builder, reg)?;
                }
                self.drop_owned_temps(builder, &[fn_temp]);
                let halt_block = emit_halt_check(builder, result);
                self.define_register(builder, *dest, RawKind::OwnedVal, result)?;
                self.jump_to_next(builder, ip)?;
                self.emit_halt_return(builder, halt_block);
                Ok(EmitResult::Handled)
            }
            Instruction::StrStartsWith {
                dest,
                string,
                prefix,
            } => {
                let string_kind = self.register_kind(*string)?;
                let prefix_kind = self.register_kind(*prefix)?;
                if matches!(
                    string_kind,
                    RawKind::OwnedVal | RawKind::TypeTag | RawKind::StringConst
                ) || matches!(
                    prefix_kind,
                    RawKind::OwnedVal | RawKind::TypeTag | RawKind::StringConst
                ) {
                    let (str_ptr, str_temp) = self.owned_operand(builder, *string)?;
                    let (prefix_ptr, prefix_temp) = self.owned_operand(builder, *prefix)?;
                    let call = builder
                        .ins()
                        .call(self.helper_refs.str_starts_with, &[str_ptr, prefix_ptr]);
                    let result = builder.inst_results(call)[0];
                    self.drop_owned_temps(builder, &[str_temp, prefix_temp]);
                    self.define_register(builder, *dest, RawKind::Bool, result)?;
                } else {
                    let raw = builder.ins().iconst(types::I64, 0);
                    self.define_register(builder, *dest, RawKind::Bool, raw)?;
                }
                self.jump_to_next(builder, ip)?;
                Ok(EmitResult::Handled)
            }
            Instruction::DynamicDotAccess {
                dest,
                object,
                property,
            } => {
                let (obj_ptr, obj_temp) = self.owned_operand(builder, *object)?;
                let (prop_ptr, prop_temp) = self.owned_operand(builder, *property)?;
                let take = self.takes_part(builder, ip, *object);
                let call = builder.ins().call(
                    self.helper_refs.dynamic_dot_access,
                    &[obj_ptr, prop_ptr, take],
                );
                let result = builder.inst_results(call)[0];
                self.drop_owned_temps(builder, &[obj_temp, prop_temp]);
                let halt_block = emit_halt_check(builder, result);
                self.define_register(builder, *dest, RawKind::OwnedVal, result)?;
                self.jump_to_next(builder, ip)?;
                self.emit_halt_return(builder, halt_block);
                Ok(EmitResult::Handled)
            }
            Instruction::DynamicDotSet {
                object,
                property,
                value,
                back,
            } => {
                let object_idx = self.remap_reg(*object)?;
                let (prop_ptr, prop_temp) = self.owned_operand(builder, *property)?;
                let (val_ptr, val_temp) = self.owned_operand(builder, *value)?;
                let back = builder.ins().iconst(types::I64, i64::from(*back));
                // The helper takes the object and returns its replacement. A
                // halt leaves the register empty, so the exit doesn't read the
                // sentinel as a handle.
                let target = self.give_operand(builder, *object)?;
                let call = builder.ins().call(
                    self.helper_refs.dynamic_dot_set,
                    &[target, prop_ptr, val_ptr, back],
                );
                let result = builder.inst_results(call)[0];
                self.drop_owned_temps(builder, &[prop_temp, val_temp]);
                let halt_block = emit_halt_check(builder, result);
                self.define_register(builder, *object, RawKind::OwnedVal, result)?;
                self.jump_to_next(builder, ip)?;
                self.emit_halt_return_excluding(builder, halt_block, &[object_idx]);
                Ok(EmitResult::Handled)
            }
            Instruction::DotSet {
                object,
                property,
                value,
                back,
            } => {
                let object_idx = self.remap_reg(*object)?;
                let prop_val = baked_owned_val(constant_property(self.program, *property)?);
                let prop_ptr = builder.ins().iconst(types::I64, prop_val);
                let (val_ptr, val_temp) = self.owned_operand(builder, *value)?;
                let back = builder.ins().iconst(types::I64, i64::from(*back));
                let target = self.give_operand(builder, *object)?;
                let call = builder
                    .ins()
                    .call(self.helper_refs.dot_set, &[target, prop_ptr, val_ptr, back]);
                let result = builder.inst_results(call)[0];
                self.drop_owned_temps(builder, &[val_temp]);
                let halt_block = emit_halt_check(builder, result);
                self.define_register(builder, *object, RawKind::OwnedVal, result)?;
                self.jump_to_next(builder, ip)?;
                self.emit_halt_return_excluding(builder, halt_block, &[object_idx]);
                Ok(EmitResult::Handled)
            }
            Instruction::MakeVecWithSpread {
                dest,
                elements_start,
                count,
                spread_mask,
            } => {
                let n = *count as usize;
                let pairs_slot = builder.create_sized_stack_slot(StackSlotData::new(
                    StackSlotKind::ExplicitSlot,
                    (n * 2 * 8) as u32,
                    3,
                ));
                // Elements nothing reads again go to the helper as they are,
                // so a leading spread held alone keeps its storage.
                let range_dead = self.move_flags(ip) & crate::lang::moves::flag::RANGE != 0;
                let mut taken = Vec::new();
                for i in 0..n {
                    let reg = *elements_start + i as u32;
                    let kind = self.register_kind(reg)?;
                    let raw = self.reg_value(builder, reg)?;
                    let (eff_kind, eff_raw) = normalize_for_trampoline(builder, kind, raw);
                    let give = range_dead
                        && kind == RawKind::OwnedVal
                        && eff_kind == RawKind::OwnedVal
                        && self.owns_register(reg);
                    if give {
                        taken.push(reg);
                    }
                    let kind_val = builder.ins().iconst(
                        types::I64,
                        if give {
                            HELPER_VAL_KIND_OWNED_TAKE
                        } else {
                            helper_value_kind(eff_kind)
                        },
                    );
                    builder
                        .ins()
                        .stack_store(types::I64, kind_val, pairs_slot, (i * 2 * 8) as i32);
                    // Borrow convention: the trampoline clones what it needs
                    // and the source register keeps the value alive across the
                    // call, so no extra refcount is taken here (cloning leaked
                    // one count per call).
                    builder.ins().stack_store(
                        types::I64,
                        eff_raw,
                        pairs_slot,
                        (i * 2 * 8 + 8) as i32,
                    );
                }
                let args_buf = builder.ins().stack_addr(self.ptr_ty, pairs_slot, 0);
                let count_val = builder.ins().iconst(types::I64, n as i64);
                let mask_val = builder.ins().iconst(types::I64, *spread_mask as i64);
                let call = builder.ins().call(
                    self.helper_refs.make_vec_with_spread,
                    &[args_buf, count_val, mask_val],
                );
                let result = builder.inst_results(call)[0];
                for reg in taken {
                    self.clear_register(builder, reg)?;
                }
                self.emit_halt_exit_before_redefining(builder, result);
                self.define_register(builder, *dest, RawKind::OwnedVal, result)?;
                self.jump_to_next(builder, ip)?;
                Ok(EmitResult::Handled)
            }
            Instruction::StoreGlobal {
                namespace,
                var_name,
                value,
            } => {
                let ns_name = constant_string(self.program, *namespace)?;
                let ns_val = baked_owned_val(Val::Str(ns_name.to_string().into()));
                let ns_ptr = builder.ins().iconst(types::I64, ns_val);
                let name = constant_string(self.program, *var_name)?;
                let name_val = baked_owned_val(Val::Str(name.to_string().into()));
                let name_ptr = builder.ins().iconst(types::I64, name_val);
                let (val_ptr, val_temp) = self.owned_operand(builder, *value)?;
                builder
                    .ins()
                    .call(self.helper_refs.store_global, &[ns_ptr, name_ptr, val_ptr]);
                self.drop_owned_temps(builder, &[val_temp]);
                self.jump_to_next(builder, ip)?;
                Ok(EmitResult::Handled)
            }
            Instruction::SetNamespace { namespace } => {
                let ns_name = constant_string(self.program, *namespace)?;
                let ns_val = baked_owned_val(Val::Str(ns_name.to_string().into()));
                let ns_ptr = builder.ins().iconst(types::I64, ns_val);
                builder
                    .ins()
                    .call(self.helper_refs.set_namespace, &[ns_ptr]);
                self.jump_to_next(builder, ip)?;
                Ok(EmitResult::Handled)
            }
            Instruction::CallNative {
                dest,
                function,
                args_start,
                args_count,
            } => {
                let count = *args_count as usize;
                let pairs_slot = builder.create_sized_stack_slot(StackSlotData::new(
                    StackSlotKind::ExplicitSlot,
                    (count * 2 * 8) as u32,
                    3,
                ));
                for i in 0..count {
                    let reg = *args_start + i as u32;
                    let kind = self.register_kind(reg)?;
                    let raw = self.reg_value(builder, reg)?;
                    let (eff_kind, eff_raw) = normalize_for_trampoline(builder, kind, raw);
                    let kind_val = builder
                        .ins()
                        .iconst(types::I64, helper_value_kind(eff_kind));
                    builder
                        .ins()
                        .stack_store(types::I64, kind_val, pairs_slot, (i * 2 * 8) as i32);
                    // Borrow convention: the trampoline clones what it needs
                    // and the source register keeps the value alive across the
                    // call, so no extra refcount is taken here (cloning leaked
                    // one count per call).
                    builder.ins().stack_store(
                        types::I64,
                        eff_raw,
                        pairs_slot,
                        (i * 2 * 8 + 8) as i32,
                    );
                }
                let args_buf = builder.ins().stack_addr(self.ptr_ty, pairs_slot, 0);
                let func_id_val = builder.ins().iconst(types::I64, *function as i64);
                let count_val = builder.ins().iconst(types::I64, count as i64);
                let call = builder.ins().call(
                    self.helper_refs.call_native,
                    &[func_id_val, args_buf, count_val],
                );
                let result = builder.inst_results(call)[0];
                let halt_block = emit_halt_check(builder, result);
                self.define_register(builder, *dest, RawKind::OwnedVal, result)?;
                self.jump_to_next(builder, ip)?;
                self.emit_halt_return(builder, halt_block);
                Ok(EmitResult::Handled)
            }
            Instruction::DefineFunction { dest, function_id } => {
                let fid_val = builder.ins().iconst(types::I64, *function_id as i64);
                let call = builder
                    .ins()
                    .call(self.helper_refs.define_function, &[fid_val]);
                let result = builder.inst_results(call)[0];
                self.define_register(builder, *dest, RawKind::OwnedVal, result)?;
                self.jump_to_next(builder, ip)?;
                Ok(EmitResult::Handled)
            }
            Instruction::LoadScoped {
                dest,
                var_name,
                scope_depth,
            } => {
                let name = constant_string(self.program, *var_name)?;
                let name_val = baked_owned_val(Val::Str(name.to_string().into()));
                let name_ptr = builder.ins().iconst(types::I64, name_val);
                let depth_val = builder.ins().iconst(types::I64, *scope_depth as i64);
                let call = builder
                    .ins()
                    .call(self.helper_refs.load_scoped, &[name_ptr, depth_val]);
                let result = builder.inst_results(call)[0];
                self.define_register(builder, *dest, RawKind::OwnedVal, result)?;
                self.jump_to_next(builder, ip)?;
                Ok(EmitResult::Handled)
            }
            Instruction::CaptureVar {
                dest,
                var_name,
                scope_depth,
            } => {
                let name = constant_string(self.program, *var_name)?;
                let name_val = baked_owned_val(Val::Str(name.to_string().into()));
                let name_ptr = builder.ins().iconst(types::I64, name_val);
                let depth_val = builder.ins().iconst(types::I64, *scope_depth as i64);
                let call = builder
                    .ins()
                    .call(self.helper_refs.capture_var, &[name_ptr, depth_val]);
                let result = builder.inst_results(call)[0];
                self.define_register(builder, *dest, RawKind::OwnedVal, result)?;
                self.jump_to_next(builder, ip)?;
                Ok(EmitResult::Handled)
            }
            Instruction::CheckConstraint {
                dest,
                src,
                spec,
                test,
            } => {
                let spec_val = match self.program.constants.get(*spec as usize) {
                    Some(Constant::Val(v)) => v,
                    _ => return Err(format!("CheckConstraint: invalid spec constant {}", spec)),
                };
                let src_kind = self.register_kind(*src)?;
                // A function's prologue or return check of a raw value whose
                // spec can't convert it: a pass keeps the raw value, so it
                // keeps its kind, and a failure returns the `ConstraintError`
                // here, as the `ReturnIfErr` or `Return` after it would.
                let fused = !*test
                    && self.function_body
                    && !self.error_capture_active
                    && matches!(src_kind, RawKind::Int | RawKind::Dec | RawKind::Bool)
                    && matches!(
                        instructions.get(ip + 1),
                        Some(
                            Instruction::ReturnIfErr { src: checked }
                                | Instruction::Return { value: checked }
                        ) if checked == dest
                    )
                    && get_val(spec_val, "type")
                        .is_some_and(|node| spec_keeps_raw_kind(self.program, node, src_kind, 0));
                let spec_raw = builder
                    .ins()
                    .iconst(types::I64, baked_owned_val(spec_val.clone()));
                let (src_val, src_temp) = self.owned_operand(builder, *src)?;
                let test_flag = builder.ins().iconst(types::I64, i64::from(*test));
                let call = builder.ins().call(
                    self.helper_refs.check_constraint,
                    &[src_val, spec_raw, test_flag],
                );
                let result = builder.inst_results(call)[0];
                self.drop_owned_temps(builder, &[src_temp]);
                // The halt exit releases `dest` as it holds now, before the
                // check's result takes it.
                self.emit_halt_exit_before_redefining(builder, result);
                if fused {
                    let call = builder.ins().call(self.helper_refs.is_err, &[result]);
                    let is_err = builder.inst_results(call)[0];
                    let error_block = builder.create_block();
                    let ok_block = builder.create_block();
                    builder.ins().brif(is_err, error_block, &[], ok_block, &[]);

                    builder.switch_to_block(error_block);
                    builder.seal_block(error_block);
                    self.emit_exit(builder, result);

                    builder.switch_to_block(ok_block);
                    builder.seal_block(ok_block);
                    drop_owned_raw(builder, &self.helper_refs, result);
                    let raw = self.reg_value(builder, *src)?;
                    self.define_register(builder, *dest, src_kind, raw)?;
                } else {
                    self.define_register(builder, *dest, RawKind::OwnedVal, result)?;
                }
                self.jump_to_next(builder, ip)?;
                Ok(EmitResult::Handled)
            }
            // A raw parameter's kind was guarded on entry, so one in the mask
            // needs no code at all. An owned one is tested in place: a self
            // call can pass any owned value.
            Instruction::CheckParam {
                var_name,
                spec,
                mask,
                each,
            } => {
                use crate::lang::bytecode::param_mask as kinds;
                let name = constant_string(self.program, *var_name)?;
                let Some(&(var, kind)) = self.locals.get(name) else {
                    return Err(unsupported_jit_bailout(
                        "check_param",
                        format!("parameter '{}' isn't a local", name),
                    ));
                };
                let raw_bit = match kind {
                    RawKind::Int => Some(kinds::INT),
                    RawKind::Dec => Some(kinds::DEC),
                    RawKind::Bool => Some(kinds::BOOL),
                    RawKind::Null => Some(kinds::NULL),
                    _ => None,
                };
                if !*each && raw_bit.is_some_and(|bit| mask & bit != 0) {
                    self.jump_to_next(builder, ip)?;
                    return Ok(EmitResult::Handled);
                }
                // A raw value outside the mask is converted or fails, and a
                // converted local would change kind: the interpreter runs this
                // signature, as it does a body that can't return from here.
                if kind != RawKind::OwnedVal || !self.function_body || self.error_capture_active {
                    return Err(unsupported_jit_bailout(
                        "check_param",
                        format!("parameter '{}' needs the checked path", name),
                    ));
                }
                let spec_val = match self.program.constants.get(*spec as usize) {
                    Some(Constant::Val(v)) => v,
                    _ => return Err(format!("CheckParam: invalid spec constant {}", spec)),
                };
                let spec_raw = builder
                    .ins()
                    .iconst(types::I64, baked_owned_val(spec_val.clone()));
                let mask_raw = builder.ins().iconst(types::I64, i64::from(*mask));
                let each_raw = builder.ins().iconst(types::I64, i64::from(*each));
                let value = var.get(builder);
                let call = builder.ins().call(
                    self.helper_refs.check_param,
                    &[value, spec_raw, mask_raw, each_raw],
                );
                let result = builder.inst_results(call)[0];
                let halt_block = emit_halt_check(builder, result);
                let checked_block = builder.create_block();
                let next = self
                    .blocks
                    .get(ip + 1)
                    .copied()
                    .ok_or_else(|| "CheckParam at end of block list".to_string())?;
                builder.ins().brif(result, checked_block, &[], next, &[]);

                builder.switch_to_block(checked_block);
                builder.seal_block(checked_block);
                let call = builder.ins().call(self.helper_refs.is_err, &[result]);
                let is_err = builder.inst_results(call)[0];
                let error_block = builder.create_block();
                let converted_block = builder.create_block();
                builder
                    .ins()
                    .brif(is_err, error_block, &[], converted_block, &[]);

                builder.switch_to_block(error_block);
                builder.seal_block(error_block);
                self.emit_exit(builder, result);

                builder.switch_to_block(converted_block);
                builder.seal_block(converted_block);
                drop_owned_var(builder, &self.helper_refs, var);
                var.set(builder, result);
                builder.ins().jump(next, &[]);

                self.emit_halt_return(builder, halt_block);
                Ok(EmitResult::Handled)
            }
            // Proofs for the call after it, which passes them on when it
            // goes through the VM (see `emit_call_user_function`).
            Instruction::ProvenArgs { .. } => {
                self.jump_to_next(builder, ip)?;
                Ok(EmitResult::Handled)
            }
            // Flow-level instructions (BeginFlow, EndFlow, CondBranch*, Pipe,
            // Return, ReturnIfErr, TailCall) are handled by the second-phase
            // dispatch in build_supported_body. Unrecognized instructions
            // also flow through here and cause a bail-out in that second phase.
            _ => Ok(EmitResult::Unhandled),
        }
    }
}

/// How many iterations of a tail loop pass between two checks for a
/// cancellation.
const CANCEL_POLL_INTERVAL: i64 = 1023;

/// The iteration after which a call's tail loop first checks. A function
/// that loops and calls itself can run many short loops, none as long as the
/// interval, at depths where its calls don't check either; so each call that
/// loops at all checks once.
const FIRST_CANCEL_POLL: i64 = 1;

#[allow(clippy::too_many_arguments)]
fn build_supported_body(
    builder: &mut FunctionBuilder<'_>,
    program: &BytecodeProgram,
    function_id: FunctionId,
    function_info: &FunctionInfo,
    signature: &TypeSig,
    ptr_ty: Type,
    self_func_ref: FuncRef,
    helper_refs: JitHelperRefs,
    prediction: ReturnPrediction,
    call_scope: CallScope<'_>,
    share_exits: bool,
) -> Result<JitValueKind, String> {
    let instructions = &function_info.instructions;
    if instructions.is_empty() {
        return Err("Cannot JIT empty function".to_string());
    }
    let used_regs = collect_used_registers(instructions);
    let remap: AHashMap<u32, usize> = used_regs
        .iter()
        .enumerate()
        .map(|(idx, &reg)| (reg, idx))
        .collect();
    let register_count = remap.len();

    let entry_block = builder.create_block();
    let blocks: Vec<_> = (0..instructions.len())
        .map(|_| builder.create_block())
        .collect();
    builder.append_block_params_for_function_params(entry_block);
    builder.switch_to_block(entry_block);
    builder.seal_block(entry_block);

    let frame = Rc::new(Frame {
        exits: share_exits.then(|| RefCell::new(SharedExits::new(builder))),
        inline_releases: Cell::new(0),
    });
    let mut registers = Vec::with_capacity(register_count);
    let register_kinds = vec![None; register_count];
    if share_exits {
        // The body's start gives those that own a value their null.
        registers.extend((0..register_count).map(|_| frame.place(builder)));
    } else {
        let zero = builder.ins().iconst(types::I64, 0);
        for _ in 0..register_count {
            let place = frame.place(builder);
            place.set(builder, zero);
            registers.push(place);
        }
    }

    let arg_ptr = builder.block_params(entry_block)[0];
    let ret_ptr = builder.block_params(entry_block)[1];
    let call_frame = CallFrame {
        depth: builder.block_params(entry_block)[2],
        stack_limit: builder.block_params(entry_block)[3],
        counter: call_scope
            .counts_calls()
            .then(|| builder.block_params(entry_block)[4]),
    };
    let arg_layout = AbiLayout::for_args(&signature.args)?;
    let mut locals: AHashMap<String, (Place, RawKind)> = AHashMap::new();
    let mut param_locals: Vec<(Place, RawKind)> =
        Vec::with_capacity(function_info.param_names.len());
    for (idx, param_name) in function_info.param_names.iter().enumerate() {
        let tag = signature
            .args
            .get(idx)
            .ok_or_else(|| "Missing JIT signature arg".to_string())?;
        let kind = tag
            .raw_kind()
            .ok_or_else(|| format!("Unsupported parameter type for JIT: {:?}", tag))?;
        let var = frame.place(builder);
        let offset = arg_layout.offset(idx)? as i64;
        let value = match kind {
            RawKind::Int | RawKind::Bool => {
                builder
                    .ins()
                    .load(types::I64, MemFlagsData::new(), arg_ptr, offset as i32)
            }
            RawKind::Null => builder.ins().iconst(types::I64, 0),
            RawKind::OwnedVal => {
                builder
                    .ins()
                    .load(types::I64, MemFlagsData::new(), arg_ptr, offset as i32)
            }
            RawKind::Dec => {
                let slot = builder.create_sized_stack_slot(StackSlotData::new(
                    StackSlotKind::ExplicitSlot,
                    mem::size_of::<D256>() as u32,
                    3,
                ));
                let slot_ptr = builder.ins().stack_addr(ptr_ty, slot, 0);
                let src_ptr = builder.ins().iadd_imm_s(arg_ptr, offset);
                builder
                    .ins()
                    .call(helper_refs.copy_dec, &[src_ptr, slot_ptr]);
                slot_ptr
            }
            RawKind::TypeTag | RawKind::StringConst => {
                return Err("Internal JIT token parameters are not supported".to_string());
            }
        };
        var.set(builder, value);
        locals.insert(param_name.clone(), (var, kind));
        param_locals.push((var, kind));
    }

    let mut ctx = EmitCtx {
        program,
        function_id,
        signature,
        ptr_ty,
        self_func_ref,
        helper_refs,
        arg_layout,
        expected_return_kind: prediction.kind,
        blocks,
        remap,
        registers,
        register_kinds,
        compile_time_owned: std::collections::HashSet::new(),
        locals,
        thunk_registry: AHashMap::new(),
        scope_snapshots: Vec::new(),
        open_accumulators: Vec::new(),
        outer_held: Vec::new(),
        frame: Rc::clone(&frame),
        only_computes: only_computes(program, function_id, function_info, call_scope),
        error_capture_active: false,
        relies_on_expected_return: false,
        function_body: true,
        returned_use: NumericErrUse::Returned,
        call_scope,
        call_frame,
        // A plan that doesn't fit the instructions moves nothing.
        moves: if function_info.moves.len() == instructions.len() {
            &function_info.moves
        } else {
            &[]
        },
        planned: instructions,
        emptied: Vec::new(),
    };

    // Guards, as the interpreter's call entry has: the call's depth against
    // `max_recursion_depth`, then a stack slot's address (a proxy for the
    // stack pointer) against the thread's stack limit. A refused call
    // releases the owned arguments it was given.
    let max_depth = i64::try_from(max_recursion_depth()).unwrap_or(i64::MAX);
    let depth_ok = builder.ins().icmp_imm_s(
        cranelift_codegen::ir::condcodes::IntCC::SignedLessThanOrEqual,
        call_frame.depth,
        max_depth,
    );
    let stack_block = builder.create_block();
    let depth_block = builder.create_block();
    builder
        .ins()
        .brif(depth_ok, stack_block, &[], depth_block, &[]);

    builder.switch_to_block(depth_block);
    builder.seal_block(depth_block);
    for &(var, kind) in &param_locals {
        if kind == RawKind::OwnedVal {
            drop_owned_var(builder, &helper_refs, var);
        }
    }
    let sentinel = builder.ins().iconst(types::I64, JIT_RECURSION_LIMIT);
    builder.ins().return_(&[sentinel]);

    builder.switch_to_block(stack_block);
    builder.seal_block(stack_block);
    let guard_slot =
        builder.create_sized_stack_slot(StackSlotData::new(StackSlotKind::ExplicitSlot, 8, 0));
    let sp_proxy = builder.ins().stack_addr(ptr_ty, guard_slot, 0);
    let stack_ok = builder.ins().icmp(
        cranelift_codegen::ir::condcodes::IntCC::UnsignedGreaterThan,
        sp_proxy,
        call_frame.stack_limit,
    );
    let body_block = builder.create_block();
    let overflow_block = builder.create_block();
    builder
        .ins()
        .brif(stack_ok, body_block, &[], overflow_block, &[]);

    builder.switch_to_block(overflow_block);
    builder.seal_block(overflow_block);
    for &(var, kind) in &param_locals {
        if kind == RawKind::OwnedVal {
            drop_owned_var(builder, &helper_refs, var);
        }
    }
    let sentinel = builder.ins().iconst(types::I64, JIT_STACK_EXHAUSTED);
    builder.ins().return_(&[sentinel]);

    builder.switch_to_block(body_block);
    builder.seal_block(body_block);
    let cancel_budget = builder.declare_var(types::I32);
    // VM entry samples ordinary calls. Tail loops count their iterations in
    // this local counter, and direct self-calls, which bypass the VM's
    // dispatch, sample by depth (see `emit_self_call_cancel_poll`). A
    // recursive call makes no helper call on entry: polling on every entry
    // cost a third of a recursive call.
    let initial_budget = builder.ins().iconst(types::I32, FIRST_CANCEL_POLL);
    builder.def_var(cancel_budget, initial_budget);
    // Where each run of the body starts: the call's, and one per iteration of
    // a self tail call's loop.
    let start_block = if share_exits {
        let start_block = builder.create_block();
        builder.ins().jump(start_block, &[]);
        builder.switch_to_block(start_block);
        start_block
    } else {
        ctx.blocks[0]
    };
    builder.ins().jump(ctx.blocks[0], &[]);
    // In a body that shares its exits, where a self tail call leaves the
    // parameters of the next iteration while the last one's are released.
    let next_params: Vec<Place> = param_locals
        .iter()
        .filter(|_| share_exits)
        .map(|_| frame.place(builder))
        .collect();

    let mut active_flows: Vec<ActiveFlowState> = Vec::new();
    let mut return_kind: Option<JitValueKind> = None;
    let fused_plans = if call_scope.fuses_pipelines() {
        jit_hof::detect_compilable_pipelines(instructions, program, Some(function_info))
    } else {
        Vec::new()
    };
    let mut open_fused_run: Option<OpenFusedRun> = None;

    for (ip, instruction) in instructions.iter().enumerate() {
        frame.check_inline_releases()?;
        if let Some(run) = open_fused_run.take_if(|run| run.resume_ip == ip) {
            ctx.finish_fused_run(builder, run)?;
        }
        builder.switch_to_block(ctx.blocks[ip]);
        // Self-tail calls jump back to block zero; ordinary self-calls enter
        // here too. Poll even when the entire loop has been lowered to raw IR.
        if ip == 0 {
            let budget = builder.use_var(cancel_budget);
            let poll = builder.create_block();
            let resume = builder.create_block();
            let due =
                builder
                    .ins()
                    .icmp_imm_s(cranelift_codegen::ir::condcodes::IntCC::Equal, budget, 0);
            let next = builder.ins().iadd_imm_s(budget, -1);
            builder.def_var(cancel_budget, next);
            builder.ins().brif(due, poll, &[], resume, &[]);
            builder.switch_to_block(poll);
            builder.seal_block(poll);
            let reset = builder.ins().iconst(types::I32, CANCEL_POLL_INTERVAL);
            builder.def_var(cancel_budget, reset);
            let call = builder.ins().call(ctx.helper_refs.poll_cancel, &[]);
            let result = builder.inst_results(call)[0];
            let halt = emit_halt_check(builder, result);
            let checked = builder.current_block().unwrap();
            ctx.emit_halt_return(builder, halt);
            builder.switch_to_block(checked);
            builder.ins().jump(resume, &[]);
            builder.switch_to_block(resume);
            builder.seal_block(resume);
        }
        if let Some(plan) = fused_plans.iter().find(|plan| plan.first_stage_ip == ip) {
            open_fused_run = ctx.begin_fused_run(builder, plan)?;
        }

        // A collecting serial flow (`All<Vec>` / `All<Map>`) gathers each
        // binding made directly in its body, as the interpreter's StoreVar
        // tracking does: the values in order, or name -> value.
        if let Instruction::StoreVar { var_name, value } = instruction
            && let Some(flow) = active_flows.last()
            && flow.flow_type == FlowType::Serial
            && let Some(acc_var) = flow.accumulator_var
        {
            let kind = ctx.register_kind(*value)?;
            let raw = ctx.reg_value(builder, *value)?;
            let value_owned = if kind == RawKind::OwnedVal {
                clone_owned_raw(builder, &ctx.helper_refs, raw)
            } else {
                promote_to_owned(builder, &ctx.helper_refs, kind, raw)?
            };
            emit_accumulate(
                builder,
                &ctx.helper_refs,
                acc_var,
                flow.result_modifier,
                || {
                    constant_string(program, *var_name).map(|name| {
                        crate::lang::compiler::local_names::written_name(name).to_string()
                    })
                },
                value_owned,
            )?;
        }

        match ctx.emit_instruction(builder, ip, instruction, instructions)? {
            EmitResult::Handled => {
                continue;
            }
            EmitResult::Unhandled => {}
        }

        match instruction {
            Instruction::BeginFlow {
                flow_type,
                result_modifier,
                source,
                origin_name,
            } => {
                let flow_type = *flow_type;
                let result_modifier = *result_modifier;
                // The interpreter runs a parallel flow's independent bindings
                // concurrently, and binds each for the siblings that read it.
                // Compiled code ran them one at a time and bound none, so a
                // binding reading a sibling failed. The function stays
                // interpreted: its body won't change, so this isn't retried.
                if flow_type == FlowType::Parallel {
                    return Err(
                        "JIT does not compile parallel flows: the interpreter runs them"
                            .to_string(),
                    );
                }
                if !matches!(
                    flow_type,
                    FlowType::Cond
                        | FlowType::Match
                        | FlowType::CondAll
                        | FlowType::MatchAll
                        | FlowType::Serial
                        | FlowType::Pipe
                ) {
                    return Err(format!("Unsupported flow type for JIT: {:?}", flow_type));
                }
                // A collecting serial flow, such as a body returning
                // `All<Vec>`, gathers the bindings it makes. Compiled code
                // never saw them and returned an empty collection.
                if flow_type == FlowType::Serial
                    && matches!(
                        result_modifier,
                        FlowResultModifier::Map | FlowResultModifier::Vec
                    )
                {
                    return Err(unsupported_jit_bailout(
                        "serial_collect",
                        "JIT does not collect a serial flow's bindings",
                    ));
                }
                let pre_flow_owned: Vec<usize> = ctx
                    .register_kinds
                    .iter()
                    .enumerate()
                    .filter(|(idx, k)| {
                        **k == Some(RawKind::OwnedVal) && !ctx.compile_time_owned.contains(idx)
                    })
                    .map(|(idx, _)| idx)
                    .collect();
                let accumulator_var = if matches!(
                    result_modifier,
                    FlowResultModifier::Map | FlowResultModifier::Vec
                ) {
                    let init = emit_empty_accumulator(builder, &ctx.helper_refs, result_modifier);
                    let var = ctx.frame.place(builder);
                    var.set(builder, init);
                    ctx.frame.owns(var);
                    ctx.open_accumulators.push(var);
                    Some(var)
                } else {
                    None
                };
                let end_ip = find_matching_end_flow(instructions, ip)?;
                let result_reg = if let Instruction::EndFlow { dest } = &instructions[end_ip] {
                    Some(*dest)
                } else {
                    None
                };
                // The arms of a flow that gives one result all store it in one
                // register, which has to hold one kind. A collecting flow
                // boxes every arm's result already.
                let force_owned_result = accumulator_var.is_none()
                    && flow_type != FlowType::Pipe
                    && (prediction.box_flows
                        || flow_needs_owned_result(
                            &FlowScan {
                                instructions,
                                program,
                                registers: ctx
                                    .remap
                                    .iter()
                                    .filter_map(|(&reg, &idx)| {
                                        ctx.register_kinds[idx].map(|kind| (reg, kind))
                                    })
                                    .collect(),
                                locals: &ctx.locals,
                                function_id,
                                self_call: ctx.expected_return_kind.map(JitValueKind::raw_kind),
                                params: &param_locals,
                            },
                            ip,
                            end_ip,
                        ));
                active_flows.push(ActiveFlowState {
                    flow_type,
                    result_modifier,
                    end_ip,
                    result_reg,
                    merged_result_kind: None,
                    pre_flow_owned,
                    accumulator_var,
                    flow_header_regs: Vec::new(),
                    last_pipe_reg: None,
                    pipe_steps: 0,
                    force_owned_result,
                    unmatched_is_null: accumulator_var.is_none()
                        && flow_can_end_unmatched(instructions, program, ip, end_ip),
                    tail_called: false,
                });
                // A traced inline flow is a call record of its own, and the
                // flow of the calls made in it, as in the interpreter.
                if flow_type != FlowType::Serial && ctx.call_scope.traces_flows() {
                    let origin = (*origin_name)
                        .map(|id| constant_string(program, id).map(str::to_string))
                        .transpose()?;
                    let trace = owned_flow_trace(FlowTrace {
                        flow_type,
                        origin,
                        source: source.clone(),
                    });
                    let trace = builder.ins().iconst(types::I64, trace as i64);
                    builder.ins().call(ctx.helper_refs.flow_begin, &[trace]);
                } else if flow_type != FlowType::Serial {
                    ctx.call_frame.count_call(builder);
                }
                ctx.jump_to_next(builder, ip)?;
            }
            Instruction::CondBranchStart {
                condition,
                branch_name,
                ..
            } => {
                let Some(flow) = active_flows.last_mut() else {
                    return Err("JIT CondBranchStart without active flow".to_string());
                };
                flow.tail_called = false;
                let result_idx = match flow.result_reg {
                    Some(reg) => Some(ctx.remap_reg(reg)?),
                    None => None,
                };
                for idx in ctx.owned_registers() {
                    if Some(idx) != result_idx
                        && !flow.pre_flow_owned.contains(&idx)
                        && !flow.flow_header_regs.contains(&idx)
                    {
                        flow.flow_header_regs.push(idx);
                    }
                }
                let branch_end_ip = find_matching_cond_branch_end(instructions, ip)?;
                let skip_block = next_block(&ctx.blocks, branch_end_ip)?;
                let execute_block = next_block(&ctx.blocks, ip)?;
                let cond = truthy_value(
                    builder,
                    &ctx.helper_refs,
                    &ctx.remap,
                    &ctx.registers,
                    &ctx.register_kinds,
                    *condition,
                )?;
                if flow.flow_type != FlowType::Serial && ctx.call_scope.traces_flows() {
                    // The calls a taken branch makes report it as theirs.
                    let enter_block = builder.create_block();
                    builder.ins().brif(cond, enter_block, &[], skip_block, &[]);
                    builder.switch_to_block(enter_block);
                    builder.seal_block(enter_block);
                    let name = baked_owned_val(Val::from(constant_string(program, *branch_name)?));
                    let name = builder.ins().iconst(types::I64, name);
                    builder.ins().call(ctx.helper_refs.flow_branch, &[name]);
                    builder.ins().jump(execute_block, &[]);
                } else {
                    builder
                        .ins()
                        .brif(cond, execute_block, &[], skip_block, &[]);
                }
            }
            Instruction::CondBranchEnd {
                result,
                branch_name,
            } => {
                let Some(flow) = active_flows.last_mut() else {
                    return Err("JIT CondBranchEnd without active flow".to_string());
                };
                if flow.flow_type != FlowType::Serial && ctx.call_scope.traces_flows() {
                    let none = builder.ins().iconst(types::I64, 0);
                    builder.ins().call(ctx.helper_refs.flow_branch, &[none]);
                }
                // Nothing gets here after a tail call: it jumped back, or
                // stored its result and went to the flow's end.
                if mem::take(&mut flow.tail_called) {
                    ctx.jump_to_next(builder, ip)?;
                    continue;
                }
                let mut kind = ctx.register_kind(*result)?;
                let mut raw = ctx.reg_value(builder, *result)?;

                if let Some(acc_var) = flow.accumulator_var {
                    let result_owned = if kind == RawKind::OwnedVal {
                        clone_owned_raw(builder, &ctx.helper_refs, raw)
                    } else {
                        promote_to_owned(builder, &ctx.helper_refs, kind, raw)?
                    };
                    // The branch's label, without the compiler's uniqueness
                    // suffix, as the interpreter keys it.
                    let program = ctx.program;
                    emit_accumulate(
                        builder,
                        &ctx.helper_refs,
                        acc_var,
                        flow.result_modifier,
                        || {
                            constant_string(program, *branch_name).map(|name| {
                                crate::lang::runtime::vm::user_facing_branch_name(name).to_string()
                            })
                        },
                        result_owned,
                    )?;
                    flow.merged_result_kind = Some(RawKind::OwnedVal);
                    if matches!(flow.flow_type, FlowType::Cond | FlowType::Match) {
                        // The first matching arm is the only one collected:
                        // drop what the arm made, as the single-value path
                        // below does, and skip the remaining arms.
                        let empty = builder.ins().iconst(types::I64, 0);
                        for (idx, existing_kind) in ctx.register_kinds.iter_mut().enumerate() {
                            if *existing_kind == Some(RawKind::OwnedVal)
                                && !ctx.compile_time_owned.contains(&idx)
                                && !flow.pre_flow_owned.contains(&idx)
                                && !flow.flow_header_regs.contains(&idx)
                            {
                                drop_owned_var(builder, &ctx.helper_refs, ctx.registers[idx]);
                                ctx.registers[idx].set(builder, empty);
                                *existing_kind = None;
                            }
                        }
                        let target = ctx.blocks[flow.end_ip];
                        builder.ins().jump(target, &[]);
                    } else {
                        ctx.jump_to_next(builder, ip)?;
                    }
                } else {
                    let result_reg = flow.result_reg.ok_or_else(|| {
                        "JIT flow result register was not initialized".to_string()
                    })?;
                    // When the flow's branches produce heterogeneous kinds, force
                    // every branch result to `OwnedVal` up front so the shared
                    // result register carries one uniform, memory-safe kind. This
                    // must happen before the store below, not lazily on the first
                    // mismatch, because branches are emitted sequentially and an
                    // earlier branch cannot be retro-promoted once emitted.
                    if flow.force_owned_result && kind != RawKind::OwnedVal {
                        raw = promote_to_owned(builder, &ctx.helper_refs, kind, raw)?;
                        kind = RawKind::OwnedVal;
                    }
                    if let Some(existing) = flow.merged_result_kind {
                        if existing != kind {
                            // An earlier branch already stored its raw result
                            // in the shared register, and it can't be boxed
                            // now. The prescan missed the mix, so decline the
                            // function rather than read that value as owned.
                            if existing != RawKind::OwnedVal {
                                return Err(kind_bailout(format!(
                                    "flow arms mix {existing:?} and {kind:?} results"
                                )));
                            }
                            raw = promote_to_owned(builder, &ctx.helper_refs, kind, raw)?;
                            kind = RawKind::OwnedVal;
                        }
                    } else {
                        flow.merged_result_kind = Some(kind);
                    }
                    let result_reg_idx = ctx.remap_reg(result_reg)?;
                    let result_src_idx = ctx.remap_reg(*result)?;
                    // Ownership handoff: a runtime-owned source register hands
                    // its refcount to the flow result register (its kind is
                    // cleared below, so it is never dropped again). But a
                    // source that RETAINS its OwnedVal marking after the flow
                    // — a compile-time constant handle, a pre-flow register,
                    // or a flow header — keeps its count, so the result
                    // register must take a fresh clone. Without it, the
                    // return-clone/cleanup/decode sequence consumes one count
                    // the flow never owned (freeing baked constants after a
                    // single call).
                    let src_retains_ownership = ctx.compile_time_owned.contains(&result_src_idx)
                        || flow.pre_flow_owned.contains(&result_src_idx)
                        || flow.flow_header_regs.contains(&result_src_idx);
                    if kind == RawKind::OwnedVal && src_retains_ownership {
                        raw = clone_owned_raw(builder, &ctx.helper_refs, raw);
                    }
                    for (idx, existing_kind) in ctx.register_kinds.iter().enumerate() {
                        if *existing_kind == Some(RawKind::OwnedVal)
                            && !ctx.compile_time_owned.contains(&idx)
                            && !flow.pre_flow_owned.contains(&idx)
                            && !flow.flow_header_regs.contains(&idx)
                            && idx != result_reg_idx
                            && idx != result_src_idx
                        {
                            drop_owned_var(builder, &ctx.helper_refs, ctx.registers[idx]);
                        }
                    }
                    ctx.define_register(builder, result_reg, kind, raw)?;
                    // Emptied too: a later arm's test may write one of them,
                    // and what follows the flow would release it for this arm.
                    let empty = builder.ins().iconst(types::I64, 0);
                    for (idx, existing_kind) in ctx.register_kinds.iter_mut().enumerate() {
                        if *existing_kind == Some(RawKind::OwnedVal)
                            && !ctx.compile_time_owned.contains(&idx)
                            && !flow.pre_flow_owned.contains(&idx)
                            && !flow.flow_header_regs.contains(&idx)
                            && idx != result_reg_idx
                        {
                            ctx.registers[idx].set(builder, empty);
                            *existing_kind = None;
                        }
                    }
                    if matches!(
                        flow.flow_type,
                        FlowType::Cond | FlowType::Match | FlowType::Serial | FlowType::Pipe
                    ) {
                        let target = ctx.blocks[flow.end_ip];
                        builder.ins().jump(target, &[]);
                    } else {
                        ctx.jump_to_next(builder, ip)?;
                    }
                }
            }
            Instruction::EndFlow { dest } => {
                let flow = active_flows
                    .pop()
                    .ok_or_else(|| "JIT EndFlow without active flow".to_string())?;
                if let Some(acc_var) = flow.accumulator_var {
                    // The flow's result takes over the accumulator's
                    // collection.
                    ctx.open_accumulators.retain(|&var| var != acc_var);
                    let acc_val = acc_var.get(builder);
                    ctx.define_register(builder, *dest, RawKind::OwnedVal, acc_val)?;
                } else if let Some(pipe_reg) = flow.last_pipe_reg {
                    let kind = ctx.register_kind(pipe_reg)?;
                    let mut raw = ctx.reg_value(builder, pipe_reg)?;
                    if kind == RawKind::OwnedVal {
                        raw = clone_owned_raw(builder, &ctx.helper_refs, raw);
                    }
                    ctx.define_register(builder, *dest, kind, raw)?;
                } else {
                    let result_reg = flow.result_reg.ok_or_else(|| {
                        "JIT flow result register was not initialized".to_string()
                    })?;
                    let kind = match flow.merged_result_kind {
                        Some(kind) => kind,
                        None => ctx.register_kind(result_reg)?,
                    };
                    if flow.unmatched_is_null && !matches!(kind, RawKind::OwnedVal | RawKind::Null)
                    {
                        // The register can't say that no arm ran.
                        return Err(kind_bailout(format!(
                            "a flow of {kind:?} arms can end with none taken"
                        )));
                    }
                    if flow.unmatched_is_null && kind == RawKind::OwnedVal {
                        // No owned value is 0, so a 0 here is the register's
                        // initial Null: no arm stored a result.
                        let result_idx = ctx.remap_reg(result_reg)?;
                        let slot = ctx.registers[result_idx];
                        let current = slot.get(builder);
                        let unmatched_block = builder.create_block();
                        let matched_block = builder.create_block();
                        let is_unmatched = builder.ins().icmp_imm_s(
                            cranelift_codegen::ir::condcodes::IntCC::Equal,
                            current,
                            0,
                        );
                        builder
                            .ins()
                            .brif(is_unmatched, unmatched_block, &[], matched_block, &[]);
                        builder.switch_to_block(unmatched_block);
                        builder.seal_block(unmatched_block);
                        let null = builder.ins().iconst(types::I64, 0);
                        let boxed_null =
                            promote_to_owned(builder, &ctx.helper_refs, RawKind::Null, null)?;
                        slot.set(builder, boxed_null);
                        builder.ins().jump(matched_block, &[]);
                        builder.switch_to_block(matched_block);
                        builder.seal_block(matched_block);
                        ctx.compile_time_owned.remove(&result_idx);
                        ctx.register_kinds[result_idx] = Some(RawKind::OwnedVal);
                    }
                    if *dest != result_reg {
                        let raw = ctx.reg_value(builder, result_reg)?;
                        ctx.define_register(builder, *dest, kind, raw)?;
                    }
                }
                if flow.flow_type != FlowType::Serial && ctx.call_scope.traces_flows() {
                    let (kind, raw) = match ctx.register_kinds[ctx.remap_reg(*dest)?] {
                        Some(kind) => (helper_value_kind(kind), ctx.reg_value(builder, *dest)?),
                        None => (HELPER_VAL_KIND_NULL, builder.ins().iconst(types::I64, 0)),
                    };
                    let kind = builder.ins().iconst(types::I64, kind);
                    builder.ins().call(ctx.helper_refs.flow_end, &[kind, raw]);
                }
                ctx.jump_to_next(builder, ip)?;
            }
            Instruction::CallUserFunction {
                dest,
                args_start,
                args_count,
                ..
            } => {
                ctx.emit_self_call(builder, ip, *dest, *args_start, *args_count, instructions)?;
            }
            Instruction::TailCall {
                function_id: called_function_id,
                args_start,
                args_count,
            } => {
                if *called_function_id != function_id {
                    return Err("JIT only supports self tail calls".to_string());
                }
                if let Some(flow) = active_flows.last_mut() {
                    flow.tail_called = true;
                }
                if usize::from(*args_count) != param_locals.len() {
                    return Err("JIT tail-call arity mismatch".to_string());
                }

                // Every argument is prepared as the interpreter's call
                // prepares it, and an owned one for a parameter the loop holds
                // raw (an Int, Bool, Dec or Null), such as a numeric op's
                // result or a field kept as a value, is unboxed, so the loop
                // goes on instead of nesting a call per iteration. What the
                // loop can't hold calls through the VM.
                let Some(args) = ctx.fit_self_call_args(*args_start)? else {
                    emit_tail_call_through_vm(
                        &mut ctx,
                        builder,
                        &mut active_flows,
                        function_id,
                        *args_start,
                        *args_count,
                        instructions,
                    )?;
                    continue;
                };
                let (prepared, through_vm) =
                    ctx.prepare_self_call_args(builder, *args_start, &args)?;
                // A Dec argument is staged in a slot of this call's own, then
                // copied into the slot its parameter reads from once every
                // argument is staged: an argument can read a parameter whose
                // slot another argument would otherwise overwrite first, as
                // in `f(b, a)`.
                let mut new_values = Vec::with_capacity(param_locals.len());
                for (idx, &(param_var, param_kind)) in param_locals.iter().enumerate() {
                    if let Some(value) = prepared[idx] {
                        new_values.push((param_var, param_kind, value));
                        continue;
                    }
                    let raw = ctx.reg_value(builder, *args_start + idx as u32)?;
                    let new_val = match param_kind {
                        RawKind::Dec => {
                            let staged = ctx.dec_slot(builder);
                            builder.ins().call(ctx.helper_refs.copy_dec, &[raw, staged]);
                            staged
                        }
                        RawKind::Int | RawKind::Bool | RawKind::Null => raw,
                        RawKind::OwnedVal | RawKind::TypeTag | RawKind::StringConst => {
                            return Err(format!(
                                "JIT TailCall: no value prepared for a {param_kind:?} parameter"
                            ));
                        }
                    };
                    new_values.push((param_var, param_kind, new_val));
                }

                for (_, param_kind, new_val) in &mut new_values {
                    if *param_kind == RawKind::Dec {
                        let param_slot = ctx.dec_slot(builder);
                        builder
                            .ins()
                            .call(ctx.helper_refs.copy_dec, &[*new_val, param_slot]);
                        *new_val = param_slot;
                    }
                }
                let open = active_flows
                    .iter()
                    .filter(|flow| flow.flow_type != FlowType::Serial)
                    .count();
                if open > 0 && ctx.call_scope.traces_flows() {
                    let open = builder.ins().iconst(types::I64, open as i64);
                    builder.ins().call(ctx.helper_refs.flow_unwind, &[open]);
                }
                if share_exits {
                    for (&(_, _, new_val), next) in new_values.iter().zip(&next_params) {
                        next.set(builder, new_val);
                    }
                    ctx.emit_repeat(builder, &param_locals);
                } else {
                    // Nothing else this call made outlives the jump back.
                    frame.releases_inline(ctx.held_places().len());
                    ctx.emit_drop_iteration_owned(builder, &active_flows, &param_locals)?;
                    for &(param_var, param_kind, _) in &new_values {
                        if param_kind == RawKind::OwnedVal {
                            drop_owned_var(builder, &ctx.helper_refs, param_var);
                        }
                    }
                    for (param_var, _, new_val) in new_values {
                        param_var.set(builder, new_val);
                    }
                    builder.ins().jump(start_block, &[]);
                }
                if let Some(other_block) = through_vm {
                    builder.switch_to_block(other_block);
                    builder.seal_block(other_block);
                    emit_tail_call_through_vm(
                        &mut ctx,
                        builder,
                        &mut active_flows,
                        function_id,
                        *args_start,
                        *args_count,
                        instructions,
                    )?;
                }
            }
            Instruction::ReturnIfErr { src } => {
                if ctx.error_capture_active {
                    ctx.jump_to_next(builder, ip)?;
                } else {
                    match ctx.emit_err_check(builder, ip, *src)? {
                        None => {}
                        Some((error_block, error_raw)) => {
                            builder.switch_to_block(error_block);
                            builder.seal_block(error_block);
                            let error_val = clone_owned_raw(builder, &ctx.helper_refs, error_raw);
                            ctx.emit_exit(builder, error_val);
                        }
                    }
                }
            }
            Instruction::Return { value } => {
                let mut kind = ctx.register_kind(*value)?;
                let mut raw = ctx.reg_value(builder, *value)?;
                // A box made here is the caller's; any other owned value is
                // cloned for it below.
                let mut boxed = false;
                if prediction.box_returns && kind != RawKind::OwnedVal {
                    raw = promote_to_owned(builder, &ctx.helper_refs, kind, raw)?;
                    kind = RawKind::OwnedVal;
                    boxed = true;
                }
                let current_return_kind = match kind {
                    RawKind::Int => JitValueKind::Int,
                    RawKind::Bool => JitValueKind::Bool,
                    RawKind::Dec => JitValueKind::Dec,
                    RawKind::Null => JitValueKind::Null,
                    RawKind::OwnedVal => JitValueKind::OwnedVal,
                    RawKind::TypeTag | RawKind::StringConst => {
                        return Err(kind_bailout(
                            "cannot return an internal type or string token",
                        ));
                    }
                };
                if let Some(existing) = return_kind {
                    if existing != current_return_kind {
                        return Err(kind_bailout(format!(
                            "returns mix {existing:?} and {current_return_kind:?}"
                        )));
                    }
                } else {
                    return_kind = Some(current_return_kind);
                }
                match kind {
                    RawKind::Int | RawKind::Bool => {
                        builder.ins().store(MemFlagsData::new(), raw, ret_ptr, 0);
                    }
                    RawKind::Dec => {
                        builder
                            .ins()
                            .call(ctx.helper_refs.copy_dec, &[raw, ret_ptr]);
                    }
                    RawKind::Null => {
                        let zero_val = builder.ins().iconst(types::I64, 0);
                        builder
                            .ins()
                            .store(MemFlagsData::new(), zero_val, ret_ptr, 0);
                    }
                    RawKind::OwnedVal => {
                        let returned = if boxed {
                            raw
                        } else {
                            clone_owned_raw(builder, &ctx.helper_refs, raw)
                        };
                        builder
                            .ins()
                            .store(MemFlagsData::new(), returned, ret_ptr, 0);
                    }
                    RawKind::TypeTag | RawKind::StringConst => {
                        return Err(
                            "JIT cannot persist internal type/string tokens as return values"
                                .to_string(),
                        );
                    }
                }
                let zero_ret = builder.ins().iconst(types::I64, 0);
                ctx.emit_exit(builder, zero_ret);
            }
            Instruction::Pipe { dest, src } => {
                let kind = ctx.register_kind(*src)?;
                let raw = ctx.reg_value(builder, *src)?;
                // The step's register keeps its value: `dest` takes a
                // reference of its own, as `Move` does, or both would be
                // released.
                let step_value = if kind == RawKind::OwnedVal {
                    clone_owned_raw(builder, &ctx.helper_refs, raw)
                } else {
                    raw
                };
                ctx.define_register(builder, *dest, kind, step_value)?;

                if let Some(flow) = active_flows.last_mut()
                    && flow.flow_type == FlowType::Pipe
                {
                    flow.last_pipe_reg = Some(*dest);
                    if let Some(acc_var) = flow.accumulator_var {
                        let result_owned = if kind == RawKind::OwnedVal {
                            clone_owned_raw(builder, &ctx.helper_refs, raw)
                        } else {
                            promote_to_owned(builder, &ctx.helper_refs, kind, raw)?
                        };
                        let step = flow.pipe_steps;
                        emit_accumulate(
                            builder,
                            &ctx.helper_refs,
                            acc_var,
                            flow.result_modifier,
                            || Ok(crate::lang::runtime::vm::pipe_step_key(step)),
                            result_owned,
                        )?;
                        flow.pipe_steps += 1;
                    }
                }
                ctx.jump_to_next(builder, ip)?;
            }
            // Remaining unhandled instructions are VM-only (LoadGlobal,
            // StoreScoped, VecPush) — not emitted by the compiler — or only
            // emitted in a parallel flow, which the JIT declines
            // (DeferredVarExpr).
            _ => {
                return Err(format!(
                    "Unsupported instruction for JIT: {:?}",
                    instruction
                ));
            }
        }
    }

    if let Some(exits) = &frame.exits {
        exits.borrow().finish(
            builder,
            &helper_refs,
            start_block,
            &param_locals,
            &next_params,
        );
    }
    builder.seal_all_blocks();
    let return_kind = return_kind.ok_or_else(|| "JIT function has no return".to_string())?;
    // Self-calls read their results as the prescan's kind, so the body must
    // return exactly that kind. With no prediction, none were emitted.
    if ctx.relies_on_expected_return
        && let Some(expected) = ctx.expected_return_kind
        && expected != return_kind
    {
        return Err(kind_bailout(format!(
            "return kind {return_kind:?} differs from the predicted {expected:?}"
        )));
    }
    Ok(return_kind)
}

/// An entry of a constraint spec node.
fn get_val<'v>(node: &'v Val, key: &str) -> Option<&'v Val> {
    match node {
        Val::Map(entries) => entries.get(&Val::from(key)),
        _ => None,
    }
}

/// Whether a value of raw `kind` that passes the constraint `node` comes
/// back unchanged: its base type is exactly `kind`'s, so no exact numeric
/// conversion applies.
fn spec_keeps_raw_kind(program: &BytecodeProgram, node: &Val, kind: RawKind, depth: usize) -> bool {
    if depth > 32 {
        return false;
    }
    let Some(Val::Str(node_kind)) = get_val(node, "kind") else {
        return false;
    };
    match node_kind.as_ref() {
        "refine" => get_val(node, "base")
            .is_some_and(|base| spec_keeps_raw_kind(program, base, kind, depth + 1)),
        "optional" => get_val(node, "inner")
            .is_some_and(|inner| spec_keeps_raw_kind(program, inner, kind, depth + 1)),
        "base" => {
            matches!(
                (get_val(node, "type"), kind),
                (Some(Val::Str(t)), RawKind::Int) if t.as_ref() == "Int"
            ) || matches!(
                (get_val(node, "type"), kind),
                (Some(Val::Str(t)), RawKind::Dec) if t.as_ref() == "Dec"
            ) || matches!(
                (get_val(node, "type"), kind),
                (Some(Val::Str(t)), RawKind::Bool) if t.as_ref() == "Bool"
            )
        }
        "named" => {
            let Some(Val::Str(name)) = get_val(node, "type") else {
                return false;
            };
            // The last entry for a name, as the VM's spec cache keeps it.
            program
                .constraint_types
                .iter()
                .rfind(|(type_name, _)| type_name.as_str() == name.as_ref())
                .and_then(|(_, id)| match program.constants.get(*id as usize) {
                    Some(Constant::Val(spec)) => Some(spec),
                    _ => None,
                })
                .is_some_and(|spec| spec_keeps_raw_kind(program, spec, kind, depth + 1))
        }
        "any" => true,
        _ => false,
    }
}

fn constant_string(program: &BytecodeProgram, constant: u32) -> Result<&str, String> {
    match program.constants.get(constant as usize) {
        Some(Constant::Val(Val::Str(s))) => Ok(s),
        Some(Constant::StringRef(s)) => Ok(s),
        Some(Constant::FunctionRef(s)) => Ok(s),
        _ => Err(format!("Expected string constant c{}", constant)),
    }
}

/// The key a `DotAccess` or `DotSet` names: a Str, or the Int of `value[1]`.
fn constant_property(program: &BytecodeProgram, constant: u32) -> Result<Val, String> {
    match program.constants.get(constant as usize) {
        Some(Constant::Val(Val::Int(index))) => Ok(Val::Int(*index)),
        _ => constant_string(program, constant).map(Val::from),
    }
}

fn remap_reg(remap: &AHashMap<u32, usize>, global_id: u32) -> Result<usize, String> {
    remap
        .get(&global_id)
        .copied()
        .ok_or_else(|| format!("Unmapped JIT register r{}", global_id))
}

/// A self tail call whose arguments don't fit the compiled parameters calls
/// through the VM, and its result is the open flow's.
fn emit_tail_call_through_vm(
    ctx: &mut EmitCtx<'_>,
    builder: &mut FunctionBuilder<'_>,
    active_flows: &mut [ActiveFlowState],
    function_id: u32,
    args_start: u32,
    args_count: u8,
    instructions: &[Instruction],
) -> Result<(), String> {
    let flow = active_flows
        .last_mut()
        .ok_or_else(|| "JIT TailCall outside flow".to_string())?;
    // The call's result is owned. An earlier arm's raw result is already in
    // the flow's register and can't be boxed now; a later arm boxes its own.
    match flow.merged_result_kind {
        Some(RawKind::OwnedVal) => {}
        Some(existing) => {
            return Err(kind_bailout(format!(
                "flow arms mix {existing:?} and a tail call's owned result"
            )));
        }
        None => flow.merged_result_kind = Some(RawKind::OwnedVal),
    }
    let result_reg = flow
        .result_reg
        .ok_or_else(|| "JIT flow result register not set".to_string())?;
    let end_ip = flow.end_ip;
    let helper = if ctx.program.local_functions.contains(&function_id) {
        ctx.helper_refs.tail_call_vm_local
    } else {
        ctx.helper_refs.tail_call_vm
    };
    let halt_block = ctx.emit_vm_callback_with(
        builder,
        helper,
        None,
        result_reg,
        function_id,
        args_start,
        args_count,
        instructions,
    )?;
    let end_target = ctx.blocks[end_ip];
    builder.ins().jump(end_target, &[]);
    if let Some(halt_block) = halt_block {
        ctx.emit_halt_return(builder, halt_block);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn define_register(
    builder: &mut FunctionBuilder<'_>,
    helper_refs: &JitHelperRefs,
    remap: &AHashMap<u32, usize>,
    registers: &[Place],
    register_kinds: &mut [Option<RawKind>],
    compile_time_owned: &mut std::collections::HashSet<usize>,
    dest: u32,
    kind: RawKind,
    value: cranelift_codegen::ir::Value,
) -> Result<(), String> {
    let idx = remap_reg(remap, dest)?;
    let slot = registers[idx];
    if register_kinds[idx] == Some(RawKind::OwnedVal) && !compile_time_owned.contains(&idx) {
        drop_owned_var(builder, helper_refs, slot);
    }
    compile_time_owned.remove(&idx);
    slot.set(builder, value);
    register_kinds[idx] = Some(kind);
    Ok(())
}

fn register_kind(
    remap: &AHashMap<u32, usize>,
    register_kinds: &[Option<RawKind>],
    reg: u32,
) -> Result<RawKind, String> {
    let idx = remap_reg(remap, reg)?;
    register_kinds[idx].ok_or_else(|| format!("JIT register r{} has unknown type", reg))
}

fn next_block(
    blocks: &[cranelift_codegen::ir::Block],
    ip: usize,
) -> Result<cranelift_codegen::ir::Block, String> {
    blocks
        .get(ip + 1)
        .copied()
        .ok_or_else(|| "JIT function falls off the end without a return".to_string())
}

fn jump_target(
    blocks: &[cranelift_codegen::ir::Block],
    offset: i32,
) -> Result<cranelift_codegen::ir::Block, String> {
    let idx =
        usize::try_from(offset).map_err(|_| format!("Invalid negative jump target {}", offset))?;
    blocks
        .get(idx)
        .copied()
        .ok_or_else(|| format!("Invalid jump target {}", offset))
}

fn find_matching_end_flow(instructions: &[Instruction], begin_ip: usize) -> Result<usize, String> {
    let mut depth = 0usize;
    for (idx, instruction) in instructions.iter().enumerate().skip(begin_ip) {
        match instruction {
            Instruction::BeginFlow { .. } => depth += 1,
            Instruction::EndFlow { .. } => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Ok(idx);
                }
            }
            _ => {}
        }
    }
    Err(format!(
        "No matching EndFlow found for BeginFlow at {}",
        begin_ip
    ))
}

/// What the scan behind [`flow_needs_owned_result`] knows about the body
/// around the flow.
struct FlowScan<'a> {
    instructions: &'a [Instruction],
    program: &'a BytecodeProgram,
    /// The kinds of the registers and bindings live where the flow begins.
    registers: AHashMap<u32, RawKind>,
    locals: &'a AHashMap<String, (Place, RawKind)>,
    function_id: FunctionId,
    /// The kind a self-call reads its result as.
    self_call: Option<RawKind>,
    /// The kinds of the parameters a self tail call sets again.
    params: &'a [(Place, RawKind)],
}

/// A flow the scan is inside of.
struct ScannedFlow {
    flow_type: FlowType,
    /// It collects its arms' results (`All<Map>`, `All<Vec>`).
    collects: bool,
    can_end_unmatched: bool,
    /// The kind of each arm's result so far.
    arms: Vec<RawKind>,
    /// The kind of a pipe's last step.
    last_step: Option<RawKind>,
    /// The open arm ended in a tail call: `Some(true)` when the call can go
    /// through the VM, whose result is then the arm's.
    tail_call: Option<bool>,
}

impl ScannedFlow {
    /// Whether the arms' results need one owned register: they differ in
    /// kind, or none may be taken, which gives Null. (Tagging that path with
    /// the arms' kind read the untouched register as an Int `0`, a Bool
    /// `false`, or a pointer.)
    fn needs_owned(&self) -> bool {
        self.arms.first().is_some_and(|&first| {
            self.arms.iter().any(|&kind| kind != first)
                || (self.can_end_unmatched && first != RawKind::Null)
        })
    }

    /// The kind the emitter gives the flow's result; `None` when no arm
    /// reaches the flow's end.
    fn result_kind(&self) -> Option<RawKind> {
        if self.collects || self.needs_owned() {
            return Some(RawKind::OwnedVal);
        }
        self.last_step.or_else(|| self.arms.first().copied())
    }
}

/// Whether the result register of the flow from `begin_ip` to `end_ip` has to
/// hold an owned value whichever arm runs, because the arms produce more than
/// one kind. The emitter boxes every arm's result then: a register that is an
/// `Arc<Val>` after one arm and a raw scalar after another is read as the
/// wrong one of the two.
///
/// The kinds are those the emitter gives, worked out before it runs, nested
/// flows and tail calls included. A narrow kind is only claimed when a
/// constant, a tracked binding or an operation of a fixed result kind proves
/// it; anything else counts as owned. A wrong guess costs a declined compile
/// (see `kind_bailout`), never a misread register.
fn flow_needs_owned_result(scan: &FlowScan<'_>, begin_ip: usize, end_ip: usize) -> bool {
    let program = scan.program;
    let mut registers = scan.registers.clone();
    // The bindings made in the flow, innermost scope last.
    let mut scopes: Vec<AHashMap<&str, RawKind>> = vec![AHashMap::new()];
    let mut flows: Vec<ScannedFlow> = Vec::new();

    let const_kind = |constant: u32| -> RawKind {
        match program.constants.get(constant as usize) {
            Some(Constant::Val(Val::Int(_))) => RawKind::Int,
            Some(Constant::Val(Val::Bool(_))) => RawKind::Bool,
            Some(Constant::Val(Val::Null)) => RawKind::Null,
            Some(Constant::Val(Val::Dec(_))) => RawKind::Dec,
            _ => RawKind::OwnedVal,
        }
    };

    for (ip, inst) in scan
        .instructions
        .iter()
        .enumerate()
        .take(end_ip + 1)
        .skip(begin_ip)
    {
        match inst {
            Instruction::BeginFlow {
                flow_type,
                result_modifier,
                ..
            } => {
                let collects = matches!(
                    result_modifier,
                    FlowResultModifier::Map | FlowResultModifier::Vec
                );
                flows.push(ScannedFlow {
                    flow_type: *flow_type,
                    collects,
                    can_end_unmatched: !collects
                        && find_matching_end_flow(scan.instructions, ip).is_ok_and(|end| {
                            flow_can_end_unmatched(scan.instructions, program, ip, end)
                        }),
                    arms: Vec::new(),
                    last_step: None,
                    tail_call: None,
                });
            }
            Instruction::CondBranchStart { .. } => {
                if let Some(flow) = flows.last_mut() {
                    flow.tail_call = None;
                }
            }
            Instruction::CondBranchEnd { result, .. } => {
                let kind = registers.get(result).copied().unwrap_or(RawKind::OwnedVal);
                if let Some(flow) = flows.last_mut() {
                    match flow.tail_call.take() {
                        // The jump back never reaches the flow's end.
                        Some(false) => {}
                        Some(true) => flow.arms.push(RawKind::OwnedVal),
                        None => flow.arms.push(kind),
                    }
                }
            }
            Instruction::TailCall {
                args_start,
                args_count,
                ..
            } => {
                let through_vm = scan
                    .params
                    .iter()
                    .take(usize::from(*args_count))
                    .enumerate()
                    .any(|(idx, &(_, param))| {
                        registers.get(&(*args_start + idx as u32)) != Some(&param)
                    });
                if let Some(flow) = flows.last_mut() {
                    flow.tail_call = Some(through_vm);
                }
            }
            Instruction::EndFlow { dest } => {
                let Some(flow) = flows.pop() else {
                    return true;
                };
                if flows.is_empty() {
                    return flow.needs_owned();
                }
                // Without an arm that gets there, the result is what the
                // compiler loaded into the register before the flow.
                if let Some(kind) = flow.result_kind() {
                    registers.insert(*dest, kind);
                }
            }
            Instruction::Pipe { dest, src } => {
                let kind = registers.get(src).copied().unwrap_or(RawKind::OwnedVal);
                registers.insert(*dest, kind);
                if let Some(flow) = flows.last_mut()
                    && flow.flow_type == FlowType::Pipe
                {
                    flow.last_step = Some(kind);
                }
            }
            Instruction::EnterScope { .. } => scopes.push(AHashMap::new()),
            Instruction::ExitScope => {
                if scopes.len() > 1 {
                    scopes.pop();
                }
            }
            Instruction::StoreVar { var_name, value } => {
                let kind = registers.get(value).copied().unwrap_or(RawKind::OwnedVal);
                if let Ok(name) = constant_string(program, *var_name)
                    && let Some(scope) = scopes.last_mut()
                {
                    scope.insert(name, kind);
                }
            }
            Instruction::LoadConst { dest, constant } => {
                registers.insert(*dest, const_kind(*constant));
            }
            Instruction::LoadVar { dest, var_name } => {
                let kind = constant_string(program, *var_name)
                    .ok()
                    .and_then(|name| {
                        scopes
                            .iter()
                            .rev()
                            .find_map(|scope| scope.get(name).copied())
                            .or_else(|| scan.locals.get(name).map(|(_, kind)| *kind))
                    })
                    .unwrap_or(RawKind::OwnedVal);
                registers.insert(*dest, kind);
            }
            Instruction::Move { dest, src } | Instruction::ConsumeResult { dest, value: src } => {
                let kind = registers.get(src).copied().unwrap_or(RawKind::OwnedVal);
                registers.insert(*dest, kind);
            }
            Instruction::Add { dest, left, right }
            | Instruction::Sub { dest, left, right }
            | Instruction::Mul { dest, left, right } => {
                let kind = arithmetic_result_kind(
                    registers.get(left).copied(),
                    registers.get(right).copied(),
                )
                .unwrap_or(RawKind::OwnedVal);
                registers.insert(*dest, kind);
            }
            Instruction::Eq { dest, .. }
            | Instruction::Lt { dest, .. }
            | Instruction::Gt { dest, .. }
            | Instruction::IsType { dest, .. }
            | Instruction::StrStartsWith { dest, .. }
            | Instruction::StrEndsWith { dest, .. } => {
                registers.insert(*dest, RawKind::Bool);
            }
            // Calls the emitter lowers to a raw intrinsic. Guessing owned for
            // them hid a mix with an owned branch, and a raw `true` or length
            // ended up treated as an `Arc<Val>` pointer.
            Instruction::CallUserFunction {
                dest,
                function_id,
                args_start,
                args_count,
            } => {
                let kind = if *function_id == scan.function_id && scan.self_call.is_some() {
                    scan.self_call
                } else {
                    let name = program
                        .functions
                        .get(*function_id as usize)
                        .map(|f| f.name.as_str());
                    intrinsic_call_kind(name, *args_start, *args_count, &registers)
                };
                registers.insert(*dest, kind.unwrap_or(RawKind::OwnedVal));
            }
            Instruction::Call {
                dest,
                function,
                args_start,
                args_count,
            } => {
                let name = resolve_const_function_name(scan.instructions, program, ip, *function);
                // A call through a local calls its value (see `emit_call`).
                let through_local = name.as_deref().is_some_and(|n| {
                    !n.starts_with("::")
                        && (scan.locals.contains_key(n)
                            || scopes.iter().any(|scope| scope.contains_key(n)))
                });
                let kind = if through_local {
                    None
                } else {
                    intrinsic_call_kind(name.as_deref(), *args_start, *args_count, &registers)
                };
                registers.insert(*dest, kind.unwrap_or(RawKind::OwnedVal));
            }
            // Everything else that defines a register yields a value whose kind
            // we do not statically prove here; treat as owned.
            other => {
                if let Some(dest) = single_dest_register(other) {
                    registers.insert(dest, RawKind::OwnedVal);
                }
            }
        }
    }
    true
}

/// Whether the branch `ip` starts always runs. The compiler writes a default
/// arm (`=>`, an `if`'s else) as a branch on a `true` loaded just before it.
fn is_default_branch(instructions: &[Instruction], program: &BytecodeProgram, ip: usize) -> bool {
    let Some(Instruction::CondBranchStart { condition, .. }) = instructions.get(ip) else {
        return false;
    };
    ip.checked_sub(1)
        .and_then(|previous| instructions.get(previous))
        .is_some_and(|previous| {
            matches!(
                previous,
                Instruction::LoadConst { dest, constant }
                    if dest == condition
                        && matches!(
                            program.constants.get(*constant as usize),
                            Some(Constant::Val(Val::Bool(true)))
                        )
            )
        })
}

/// Whether the flow from `begin_ip` to `end_ip` has arms and can end with
/// none of them taken: it has no default arm.
fn flow_can_end_unmatched(
    instructions: &[Instruction],
    program: &BytecodeProgram,
    begin_ip: usize,
    end_ip: usize,
) -> bool {
    let mut depth = 0usize;
    let mut has_arm = false;
    for (ip, inst) in instructions
        .iter()
        .enumerate()
        .take(end_ip)
        .skip(begin_ip + 1)
    {
        match inst {
            Instruction::BeginFlow { .. } => depth += 1,
            Instruction::EndFlow { .. } => depth = depth.saturating_sub(1),
            Instruction::CondBranchStart { .. } if depth == 0 => {
                if is_default_branch(instructions, program, ip) {
                    return false;
                }
                has_arm = true;
            }
            _ => {}
        }
    }
    has_arm
}

/// The raw kind of a call the emitter lowers to an intrinsic (see
/// `try_lower_known_core_call`), given its argument kinds; `None` when it
/// isn't lowered or its kind depends on more than this knows.
fn intrinsic_call_kind(
    name: Option<&str>,
    args_start: u32,
    args_count: u8,
    reg_kinds: &AHashMap<u32, RawKind>,
) -> Option<RawKind> {
    use KnownCoreCall::*;
    let first = reg_kinds.get(&args_start).copied();
    let second = reg_kinds.get(&(args_start + 1)).copied();
    let all_ints =
        (0..u32::from(args_count)).all(|i| reg_kinds.get(&(args_start + i)) == Some(&RawKind::Int));
    match (known_core_call(name?)?, args_count) {
        // The counts `lower_int_call` runs inline.
        (Add | Sub | Mul, 3..) | (Min | Max, 2..) if all_ints => Some(RawKind::Int),
        (Eq | Ne | Gt | Gte | Lt | Lte, 3..) if all_ints => Some(RawKind::Bool),
        (Eq | Ne, 2) | (Not | IsNull | IsSome, 1) => Some(RawKind::Bool),
        (Gt | Gte | Lt | Lte, 2) => Some(order_result_kind(first, second)),
        (IsZero, 1) if first == Some(RawKind::Int) => Some(RawKind::Bool),
        (Length, 1) if first == Some(RawKind::OwnedVal) => Some(RawKind::Int),
        (Add | Sub | Mul | Mod, 2) => arithmetic_result_kind(first, second),
        (Div, 2) => division_result_kind(first, second),
        _ => None,
    }
}

/// The kind `numeric_compare` gives an order of two operands: owned when
/// either is, since the answer may then be an Err, else `Bool`.
fn order_result_kind(left: Option<RawKind>, right: Option<RawKind>) -> RawKind {
    if left == Some(RawKind::OwnedVal) || right == Some(RawKind::OwnedVal) {
        RawKind::OwnedVal
    } else {
        RawKind::Bool
    }
}

/// The kind `numeric_binop` and `numeric_binop_int_guarded` give two
/// operands: `Int` for two `Int`s, an owned value when either is owned, else
/// `Dec`. `None` when an operand's kind is unknown or not numeric.
fn arithmetic_result_kind(left: Option<RawKind>, right: Option<RawKind>) -> Option<RawKind> {
    use RawKind::*;
    match (left?, right?) {
        (Int, Int) => Some(Int),
        (OwnedVal, Int | Dec | OwnedVal) | (Int | Dec, OwnedVal) => Some(OwnedVal),
        (Int | Dec, Int | Dec) => Some(Dec),
        _ => None,
    }
}

/// The kind `numeric_binop_dec_only` gives: owned for two `Int`s (the
/// interpreter's division decides between `Int` and `Dec`) or an owned
/// operand, else `Dec`.
fn division_result_kind(left: Option<RawKind>, right: Option<RawKind>) -> Option<RawKind> {
    use RawKind::*;
    match (left?, right?) {
        (Int, Int) | (OwnedVal, Int | Dec | OwnedVal) | (Int | Dec, OwnedVal) => Some(OwnedVal),
        (Int | Dec, Int | Dec) => Some(Dec),
        _ => None,
    }
}

/// The single destination register an instruction defines, if any. Used by the
/// conservative flow-kind pre-scan.
fn single_dest_register(inst: &Instruction) -> Option<u32> {
    match inst {
        Instruction::LoadConst { dest, .. }
        | Instruction::LoadVar { dest, .. }
        | Instruction::LoadFunctionRef { dest, .. }
        | Instruction::Move { dest, .. }
        | Instruction::Add { dest, .. }
        | Instruction::Sub { dest, .. }
        | Instruction::Mul { dest, .. }
        | Instruction::Eq { dest, .. }
        | Instruction::Lt { dest, .. }
        | Instruction::Gt { dest, .. }
        | Instruction::IsType { dest, .. }
        | Instruction::GetTypePath { dest, .. }
        | Instruction::StrStartsWith { dest, .. }
        | Instruction::StrEndsWith { dest, .. }
        | Instruction::Call { dest, .. }
        | Instruction::CallUserFunction { dest, .. }
        | Instruction::CallLambda { dest, .. }
        | Instruction::CallLibBuiltin { dest, .. }
        | Instruction::CallNative { dest, .. }
        | Instruction::CallWithSpread { dest, .. }
        | Instruction::MakeVec { dest, .. }
        | Instruction::MakeMap { dest, .. }
        | Instruction::MakeVecWithSpread { dest, .. }
        | Instruction::DotAccess { dest, .. }
        | Instruction::DynamicDotAccess { dest, .. }
        | Instruction::MergeMaps { dest, .. }
        | Instruction::TemplateInterpolate { dest, .. }
        | Instruction::WrapOk { dest, .. }
        | Instruction::DefineFunction { dest, .. }
        | Instruction::LoadScoped { dest, .. }
        | Instruction::CaptureVar { dest, .. }
        | Instruction::CheckConstraint { dest, .. } => Some(*dest),
        _ => None,
    }
}

fn find_matching_cond_branch_end(
    instructions: &[Instruction],
    branch_start_ip: usize,
) -> Result<usize, String> {
    let mut flow_depth = 0usize;
    for (idx, instruction) in instructions.iter().enumerate().skip(branch_start_ip + 1) {
        match instruction {
            Instruction::BeginFlow { .. } => flow_depth += 1,
            Instruction::EndFlow { .. } => {
                if flow_depth == 0 {
                    return Err(format!(
                        "No matching CondBranchEnd found for CondBranchStart at {}",
                        branch_start_ip
                    ));
                }
                flow_depth -= 1;
            }
            Instruction::CondBranchEnd { .. } if flow_depth == 0 => return Ok(idx),
            _ => {}
        }
    }
    Err(format!(
        "No matching CondBranchEnd found for CondBranchStart at {}",
        branch_start_ip
    ))
}

fn resolve_const_function_name(
    instructions: &[Instruction],
    program: &BytecodeProgram,
    call_ip: usize,
    fn_reg: u32,
) -> Option<String> {
    for i in (0..call_ip).rev() {
        match &instructions[i] {
            Instruction::LoadConst { dest, constant } if *dest == fn_reg => {
                return match program.constants.get(*constant as usize) {
                    Some(Constant::Val(Val::Str(s))) => Some(s.to_string()),
                    Some(Constant::StringRef(s)) => Some(s.to_string()),
                    Some(Constant::FunctionRef(s)) => Some(s.to_string()),
                    _ => None,
                };
            }
            Instruction::LoadFunctionRef {
                dest,
                function_name,
            } if *dest == fn_reg => {
                return match program.constants.get(*function_name as usize) {
                    Some(Constant::Val(Val::Str(s))) => Some(s.to_string()),
                    Some(Constant::StringRef(s)) => Some(s.to_string()),
                    Some(Constant::FunctionRef(s)) => Some(s.to_string()),
                    _ => None,
                };
            }
            Instruction::Move { dest, src } if *dest == fn_reg => {
                return resolve_const_function_name(instructions, program, i, *src);
            }
            written if jit_hof::writes_register(written, fn_reg) => {
                return None;
            }
            _ => {}
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn try_lower_known_core_call(
    builder: &mut FunctionBuilder<'_>,
    ptr_ty: Type,
    helper_refs: JitHelperRefs,
    remap: &AHashMap<u32, usize>,
    _program: &BytecodeProgram,
    registers: &[Place],
    register_kinds: &[Option<RawKind>],
    callee_name: &str,
    args_start: u32,
    args_count: u8,
    err_use: NumericErrUse,
) -> Result<Option<(RawKind, cranelift_codegen::ir::Value, NumericExits)>, String> {
    let Some(core_call) = known_core_call(callee_name) else {
        return Ok(None);
    };
    // Ints run inline at any count. What isn't lowered here is an ordinary
    // call: declining keeps the function around it compiled.
    if core_call.takes_any_count()
        && (args_count != 2 || matches!(core_call, KnownCoreCall::Min | KnownCoreCall::Max))
    {
        return lower_int_call(
            builder,
            &helper_refs,
            remap,
            registers,
            register_kinds,
            core_call,
            args_start,
            args_count,
            err_use,
        );
    }
    // Exits the caller must finish: a comparison's strict-argument halt on a
    // Result operand, or an arithmetic op's Err.
    let mut exits = NumericExits::default();

    let arg = |idx: usize| args_start + idx as u32;
    let lowered = match core_call {
        KnownCoreCall::Min | KnownCoreCall::Max | KnownCoreCall::Call | KnownCoreCall::Apply => {
            return Ok(None);
        }
        KnownCoreCall::Add => {
            if args_count != 2 {
                return Err(format!("JIT intrinsic '{}' expects 2 args", callee_name));
            }
            {
                let (kind, value, op_exits) = numeric_binop(
                    builder,
                    ptr_ty,
                    helper_refs.add_numeric,
                    &helper_refs,
                    BINOP_ADD,
                    remap,
                    registers,
                    register_kinds,
                    arg(0),
                    arg(1),
                    err_use,
                )?;
                exits = op_exits;
                (kind, value)
            }
        }
        KnownCoreCall::Sub => {
            if args_count != 2 {
                return Err(format!("JIT intrinsic '{}' expects 2 args", callee_name));
            }
            {
                let (kind, value, op_exits) = numeric_binop(
                    builder,
                    ptr_ty,
                    helper_refs.sub_numeric,
                    &helper_refs,
                    BINOP_SUB,
                    remap,
                    registers,
                    register_kinds,
                    arg(0),
                    arg(1),
                    err_use,
                )?;
                exits = op_exits;
                (kind, value)
            }
        }
        KnownCoreCall::Mul => {
            if args_count != 2 {
                return Err(format!("JIT intrinsic '{}' expects 2 args", callee_name));
            }
            {
                let (kind, value, op_exits) = numeric_binop(
                    builder,
                    ptr_ty,
                    helper_refs.mul_numeric,
                    &helper_refs,
                    BINOP_MUL,
                    remap,
                    registers,
                    register_kinds,
                    arg(0),
                    arg(1),
                    err_use,
                )?;
                exits = op_exits;
                (kind, value)
            }
        }
        KnownCoreCall::Eq => {
            if args_count != 2 {
                return Err(format!("JIT intrinsic '{}' expects 2 args", callee_name));
            }
            {
                let (value, halt_block) = numeric_eq(
                    builder,
                    helper_refs.eq_numeric,
                    helper_refs.eq_general,
                    remap,
                    registers,
                    register_kinds,
                    arg(0),
                    arg(1),
                )?;
                exits.halt = halt_block;
                (RawKind::Bool, value)
            }
        }
        KnownCoreCall::Gt => {
            let (kind, value, halt_block) = numeric_compare(
                builder,
                helper_refs.gt_numeric,
                &helper_refs,
                1, // gt
                remap,
                registers,
                register_kinds,
                arg(0),
                arg(1),
                cranelift_codegen::ir::condcodes::IntCC::SignedGreaterThan,
            )?;
            exits.halt = halt_block;
            (kind, value)
        }
        KnownCoreCall::Gte => {
            let (kind, value, halt_block) = numeric_compare(
                builder,
                helper_refs.gte_numeric,
                &helper_refs,
                3, // gte
                remap,
                registers,
                register_kinds,
                arg(0),
                arg(1),
                cranelift_codegen::ir::condcodes::IntCC::SignedGreaterThanOrEqual,
            )?;
            exits.halt = halt_block;
            (kind, value)
        }
        KnownCoreCall::Lt => {
            let (kind, value, halt_block) = numeric_compare(
                builder,
                helper_refs.lt_numeric,
                &helper_refs,
                0, // lt
                remap,
                registers,
                register_kinds,
                arg(0),
                arg(1),
                cranelift_codegen::ir::condcodes::IntCC::SignedLessThan,
            )?;
            exits.halt = halt_block;
            (kind, value)
        }
        KnownCoreCall::Lte => {
            let (kind, value, halt_block) = numeric_compare(
                builder,
                helper_refs.lte_numeric,
                &helper_refs,
                2, // lte
                remap,
                registers,
                register_kinds,
                arg(0),
                arg(1),
                cranelift_codegen::ir::condcodes::IntCC::SignedLessThanOrEqual,
            )?;
            exits.halt = halt_block;
            (kind, value)
        }
        KnownCoreCall::Div => {
            if args_count != 2 {
                return Err(format!("JIT intrinsic '{}' expects 2 args", callee_name));
            }
            // Division never uses a native Int path because:
            // 1. Int / Int can produce Dec (e.g. 3/2 = 1.5), so it takes the
            //    boxed general path; a Dec operand always yields a Dec
            // 2. Division by zero must return an error, not trap
            {
                let (kind, value, op_exits) = numeric_binop_dec_only(
                    builder,
                    ptr_ty,
                    helper_refs.div_numeric,
                    &helper_refs,
                    BINOP_DIV,
                    remap,
                    registers,
                    register_kinds,
                    arg(0),
                    arg(1),
                    err_use,
                )?;
                exits = op_exits;
                (kind, value)
            }
        }
        KnownCoreCall::Mod => {
            if args_count != 2 {
                return Err(format!("JIT intrinsic '{}' expects 2 args", callee_name));
            }
            // Mod uses a zero-guarded Int path so Int%Int returns Int
            // (not Dec), with a zero divisor's Err routed instead of trapping.
            {
                let (kind, value, op_exits) = numeric_binop_int_guarded(
                    builder,
                    ptr_ty,
                    helper_refs.mod_numeric,
                    &helper_refs,
                    BINOP_MOD,
                    remap,
                    registers,
                    register_kinds,
                    arg(0),
                    arg(1),
                    err_use,
                )?;
                exits = op_exits;
                (kind, value)
            }
        }
        KnownCoreCall::Ne => {
            let (kind, value, halt_block) = numeric_compare(
                builder,
                helper_refs.ne_numeric,
                &helper_refs,
                CMP_OP_NE, // ne
                remap,
                registers,
                register_kinds,
                arg(0),
                arg(1),
                cranelift_codegen::ir::condcodes::IntCC::NotEqual,
            )?;
            exits.halt = halt_block;
            (kind, value)
        }
        KnownCoreCall::Not => {
            if args_count != 1 {
                return Err(format!("JIT intrinsic '{}' expects 1 arg", callee_name));
            }
            let truthy = truthy_value(
                builder,
                &helper_refs,
                remap,
                registers,
                register_kinds,
                arg(0),
            )?;
            let one = builder.ins().iconst(types::I64, 1);
            let zero = builder.ins().iconst(types::I64, 0);
            (RawKind::Bool, builder.ins().select(truthy, zero, one))
        }
        KnownCoreCall::IsZero => {
            if args_count != 1 {
                return Err(format!("JIT intrinsic '{}' expects 1 arg", callee_name));
            }
            let kind = register_kind(remap, register_kinds, arg(0))?;
            if kind != RawKind::Int {
                return Ok(None);
            }
            let val = registers[remap_reg(remap, arg(0))?].get(builder);
            let cmp =
                builder
                    .ins()
                    .icmp_imm_s(cranelift_codegen::ir::condcodes::IntCC::Equal, val, 0);
            let one = builder.ins().iconst(types::I64, 1);
            let zero = builder.ins().iconst(types::I64, 0);
            (RawKind::Bool, builder.ins().select(cmp, one, zero))
        }
        KnownCoreCall::IsNull => {
            if args_count != 1 {
                return Err(format!("JIT intrinsic '{}' expects 1 arg", callee_name));
            }
            let kind = register_kind(remap, register_kinds, arg(0))?;
            let one = builder.ins().iconst(types::I64, 1);
            let zero = builder.ins().iconst(types::I64, 0);
            let result = match kind {
                RawKind::Null => one,
                RawKind::Int
                | RawKind::Bool
                | RawKind::Dec
                | RawKind::StringConst
                | RawKind::TypeTag => zero,
                RawKind::OwnedVal => {
                    let raw = registers[remap_reg(remap, arg(0))?].get(builder);
                    exits.halt = Some(emit_consume_check(builder, &helper_refs, raw, callee_name));
                    let call = builder.ins().call(helper_refs.is_null, &[raw]);
                    builder.inst_results(call)[0]
                }
            };
            (RawKind::Bool, result)
        }
        KnownCoreCall::IsSome => {
            if args_count != 1 {
                return Err(format!("JIT intrinsic '{}' expects 1 arg", callee_name));
            }
            let kind = register_kind(remap, register_kinds, arg(0))?;
            let one = builder.ins().iconst(types::I64, 1);
            let zero = builder.ins().iconst(types::I64, 0);
            let result = match kind {
                RawKind::Null => zero,
                RawKind::Int
                | RawKind::Bool
                | RawKind::Dec
                | RawKind::StringConst
                | RawKind::TypeTag => one,
                RawKind::OwnedVal => {
                    let raw = registers[remap_reg(remap, arg(0))?].get(builder);
                    exits.halt = Some(emit_consume_check(builder, &helper_refs, raw, callee_name));
                    let call = builder.ins().call(helper_refs.is_null, &[raw]);
                    let is_null = builder.inst_results(call)[0];
                    let cmp = builder.ins().icmp_imm_s(
                        cranelift_codegen::ir::condcodes::IntCC::Equal,
                        is_null,
                        0,
                    );
                    builder.ins().select(cmp, one, zero)
                }
            };
            (RawKind::Bool, result)
        }
        KnownCoreCall::And => {
            if args_count < 2 {
                return Err(format!(
                    "JIT intrinsic '{}' expects at least 2 args",
                    callee_name
                ));
            }
            if args_count != 2 {
                return Ok(None);
            }
            let truthy_a = truthy_value(
                builder,
                &helper_refs,
                remap,
                registers,
                register_kinds,
                arg(0),
            )?;
            let a_raw = registers[remap_reg(remap, arg(0))?].get(builder);
            let b_raw = registers[remap_reg(remap, arg(1))?].get(builder);
            let a_kind = register_kind(remap, register_kinds, arg(0))?;
            let b_kind = register_kind(remap, register_kinds, arg(1))?;
            if a_kind == b_kind {
                let selected = builder.ins().select(truthy_a, b_raw, a_raw);
                // For OwnedVal, the source registers still own their Arc<Val>
                // pointers. The destination needs an additional ref count;
                // otherwise the Arc may be freed while still referenced by a
                // source slot, leading to a non-deterministic use-after-free.
                let value = if a_kind == RawKind::OwnedVal {
                    clone_owned_raw(builder, &helper_refs, selected)
                } else {
                    selected
                };
                (a_kind, value)
            } else {
                return Ok(None);
            }
        }
        KnownCoreCall::Or => {
            if args_count < 2 {
                return Err(format!(
                    "JIT intrinsic '{}' expects at least 2 args",
                    callee_name
                ));
            }
            if args_count != 2 {
                return Ok(None);
            }
            let truthy_a = truthy_value(
                builder,
                &helper_refs,
                remap,
                registers,
                register_kinds,
                arg(0),
            )?;
            let a_raw = registers[remap_reg(remap, arg(0))?].get(builder);
            let b_raw = registers[remap_reg(remap, arg(1))?].get(builder);
            let a_kind = register_kind(remap, register_kinds, arg(0))?;
            let b_kind = register_kind(remap, register_kinds, arg(1))?;
            if a_kind == b_kind {
                let selected = builder.ins().select(truthy_a, a_raw, b_raw);
                // See KnownCoreCall::And — both source registers own their
                // Arc<Val> pointers, so the destination must clone the
                // selected value to take its own reference.
                let value = if a_kind == RawKind::OwnedVal {
                    clone_owned_raw(builder, &helper_refs, selected)
                } else {
                    selected
                };
                (a_kind, value)
            } else {
                return Ok(None);
            }
        }
        KnownCoreCall::Length => {
            if args_count != 1 {
                return Err(format!("JIT intrinsic '{}' expects 1 arg", callee_name));
            }
            let kind = register_kind(remap, register_kinds, arg(0))?;
            if kind != RawKind::OwnedVal {
                return Ok(None);
            }
            let raw = registers[remap_reg(remap, arg(0))?].get(builder);
            exits.halt = Some(emit_consume_check(builder, &helper_refs, raw, callee_name));
            if err_use == NumericErrUse::Kept {
                // The result is used as a value, so the Err `length` gives a
                // value that isn't a collection has to be one.
                let call = builder.ins().call(helper_refs.length_value, &[raw]);
                (RawKind::OwnedVal, builder.inst_results(call)[0])
            } else {
                let call = builder.ins().call(helper_refs.length, &[raw]);
                let len = builder.inst_results(call)[0];
                if err_use != NumericErrUse::Unread {
                    // Not a collection: route its Err as a numeric op's.
                    let not_collection = builder.ins().icmp_imm_s(
                        cranelift_codegen::ir::condcodes::IntCC::SignedLessThan,
                        len,
                        0,
                    );
                    let err_block = builder.create_block();
                    let cont_block = builder.create_block();
                    builder
                        .ins()
                        .brif(not_collection, err_block, &[], cont_block, &[]);
                    builder.switch_to_block(err_block);
                    builder.seal_block(err_block);
                    let call = builder.ins().call(helper_refs.length_value, &[raw]);
                    let err = builder.inst_results(call)[0];
                    route_numeric_err(builder, &helper_refs, err, err_use, &mut exits);
                    builder.switch_to_block(cont_block);
                    builder.seal_block(cont_block);
                }
                (RawKind::Int, len)
            }
        }
    };

    Ok(Some((lowered.0, lowered.1, exits)))
}

impl KnownCoreCall {
    /// Whether hot-std declares this function for more than two arguments.
    fn takes_any_count(self) -> bool {
        use KnownCoreCall::*;
        matches!(
            self,
            Add | Sub | Mul | Div | Min | Max | Eq | Ne | Lt | Lte | Gt | Gte
        )
    }
}

impl KnownCoreCall {
    /// Whether the VM has a faster way than the overload that declares this
    /// function, for a call by name: `native_numeric_call` for numbers (two
    /// arguments lower inline, except for `min` and `max`, which only lower
    /// for Ints), and `direct_call` for `call` and `apply`.
    fn runs_natively_at(self, args_count: u8) -> bool {
        use KnownCoreCall::*;
        match self {
            Call | Apply => args_count == 2,
            Min | Max => args_count >= 2,
            _ => self.takes_any_count() && args_count >= 3,
        }
    }
}

fn known_core_call(name: &str) -> Option<KnownCoreCall> {
    // Bare names (e.g., "add") appear in Call instructions when the compiler
    // couldn't resolve the function locally — meaning it IS the core function.
    // A user-defined function with the same name would have been resolved to
    // CallUserFunction with its specific ID, so bare names here are safe.
    match name {
        "::hot::math/add" | "add" => Some(KnownCoreCall::Add),
        "::hot::math/min" | "min" => Some(KnownCoreCall::Min),
        "::hot::math/max" | "max" => Some(KnownCoreCall::Max),
        "::hot::math/sub" | "sub" => Some(KnownCoreCall::Sub),
        "::hot::math/mul" | "mul" => Some(KnownCoreCall::Mul),
        "::hot::math/div" | "div" => Some(KnownCoreCall::Div),
        "::hot::math/mod" | "mod" => Some(KnownCoreCall::Mod),
        "::hot::cmp/eq" | "eq" => Some(KnownCoreCall::Eq),
        "::hot::cmp/ne" | "ne" => Some(KnownCoreCall::Ne),
        "::hot::cmp/gt" | "gt" => Some(KnownCoreCall::Gt),
        "::hot::cmp/gte" | "gte" => Some(KnownCoreCall::Gte),
        "::hot::cmp/lt" | "lt" => Some(KnownCoreCall::Lt),
        "::hot::cmp/lte" | "lte" => Some(KnownCoreCall::Lte),
        "::hot::bool/not" | "not" => Some(KnownCoreCall::Not),
        "::hot::math/is-zero" | "is-zero" => Some(KnownCoreCall::IsZero),
        "::hot::null/is-null" | "is-null" => Some(KnownCoreCall::IsNull),
        "::hot::null/is-some" | "is-some" => Some(KnownCoreCall::IsSome),
        "::hot::bool/and" | "and" => Some(KnownCoreCall::And),
        "::hot::bool/or" | "or" => Some(KnownCoreCall::Or),
        "::hot::coll/length" | "length" => Some(KnownCoreCall::Length),
        "::hot::lang/call" | "call" => Some(KnownCoreCall::Call),
        "::hot::lang/apply" | "apply" => Some(KnownCoreCall::Apply),
        _ => None,
    }
}

/// Exits a numeric op leaves its caller to finish
/// (`EmitCtx::finish_numeric_exits`).
#[derive(Debug, Default, Clone, Copy)]
struct NumericExits {
    /// A halt was recorded: return the failure.
    halt: Option<cranelift_codegen::ir::Block>,
    /// Return the variable's value from the frame: the op's Err, or the
    /// failure consuming it recorded.
    ret: Option<(cranelift_codegen::ir::Block, Variable)>,
}

impl NumericExits {
    fn halt(halt: Option<cranelift_codegen::ir::Block>) -> Self {
        Self { halt, ret: None }
    }
}

/// Halt on `err`, an owned Err that `consumer` consumes
/// (`hot_jit_consume_err`), and give the failure to return.
fn emit_consume_err(
    builder: &mut FunctionBuilder<'_>,
    helper_refs: &JitHelperRefs,
    err: cranelift_codegen::ir::Value,
    consumer: Consumer,
) -> cranelift_codegen::ir::Value {
    let (kind, payload, index) = match consumer {
        Consumer::Op => (CONSUMER_OP, 0, 0),
        Consumer::Match => (CONSUMER_MATCH, 0, 0),
        Consumer::Core(core, index) => (
            CONSUMER_CORE,
            baked_owned_val(Val::Str(core_call_name(core).into())),
            index,
        ),
        Consumer::Function(function_id, index) => {
            (CONSUMER_FUNCTION, i64::from(function_id), index)
        }
        Consumer::Named(function_id, index) => (CONSUMER_NAMED, i64::from(function_id), index),
    };
    let kind = builder.ins().iconst(types::I64, kind);
    let payload = builder.ins().iconst(types::I64, payload);
    let index = builder.ins().iconst(types::I64, index as i64);
    let call = builder
        .ins()
        .call(helper_refs.consume_err, &[err, kind, payload, index]);
    builder.inst_results(call)[0]
}

/// The bare name a `KnownCoreCall` is called by.
fn core_call_name(core: KnownCoreCall) -> &'static str {
    match core {
        KnownCoreCall::Add => "add",
        KnownCoreCall::Min => "min",
        KnownCoreCall::Max => "max",
        KnownCoreCall::Sub => "sub",
        KnownCoreCall::Mul => "mul",
        KnownCoreCall::Div => "div",
        KnownCoreCall::Mod => "mod",
        KnownCoreCall::Eq => "eq",
        KnownCoreCall::Ne => "ne",
        KnownCoreCall::Gt => "gt",
        KnownCoreCall::Gte => "gte",
        KnownCoreCall::Lt => "lt",
        KnownCoreCall::Lte => "lte",
        KnownCoreCall::Not => "not",
        KnownCoreCall::IsZero => "is-zero",
        KnownCoreCall::IsNull => "is-null",
        KnownCoreCall::IsSome => "is-some",
        KnownCoreCall::And => "and",
        KnownCoreCall::Or => "or",
        KnownCoreCall::Length => "length",
        KnownCoreCall::Call => "call",
        KnownCoreCall::Apply => "apply",
    }
}

/// End the current block by taking `err`, an owned Err a numeric op made,
/// out of the frame as `err_use` says: consumed, it halts; returned, it is
/// the frame's result.
fn route_numeric_err(
    builder: &mut FunctionBuilder<'_>,
    helper_refs: &JitHelperRefs,
    err: cranelift_codegen::ir::Value,
    err_use: NumericErrUse,
    exits: &mut NumericExits,
) {
    let value = if let NumericErrUse::Consumed(consumer) = err_use {
        emit_consume_err(builder, helper_refs, err, consumer)
    } else {
        err
    };
    let (block, var) = *exits
        .ret
        .get_or_insert_with(|| (builder.create_block(), builder.declare_var(types::I64)));
    builder.def_var(var, value);
    builder.ins().jump(block, &[]);
}

/// A numeric op run as the interpreter runs it, giving an owned value: an
/// Int, a Dec or an Err.
#[allow(clippy::too_many_arguments)]
fn owned_numeric_binop(
    builder: &mut FunctionBuilder<'_>,
    helper_refs: &JitHelperRefs,
    binop_op_code: i64,
    remap: &AHashMap<u32, usize>,
    registers: &[Place],
    register_kinds: &[Option<RawKind>],
    left: u32,
    right: u32,
) -> Result<(RawKind, cranelift_codegen::ir::Value, NumericExits), String> {
    let (left_tag, left_raw) =
        encode_helper_val_operand(builder, remap, registers, register_kinds, left)?;
    let (right_tag, right_raw) =
        encode_helper_val_operand(builder, remap, registers, register_kinds, right)?;
    let op_val = builder.ins().iconst(types::I64, binop_op_code);
    let call = builder.ins().call(
        helper_refs.binop_general,
        &[op_val, left_tag, left_raw, right_tag, right_raw],
    );
    let result_handle = builder.inst_results(call)[0];
    // A strict-argument halt cannot ride the OwnedVal result channel (that
    // channel carries native error values like div-by-zero, which must keep
    // flowing); the sentinel routes the frame to its error return instead.
    let halt_block = emit_halt_check(builder, result_handle);
    Ok((
        RawKind::OwnedVal,
        result_handle,
        NumericExits::halt(Some(halt_block)),
    ))
}

/// The interpreter's Int op, as an owned value: the Err of one that failed
/// (an overflow or a zero divisor), or its result.
fn int_op_err(
    builder: &mut FunctionBuilder<'_>,
    helper_refs: &JitHelperRefs,
    binop_op_code: i64,
    left: cranelift_codegen::ir::Value,
    right: cranelift_codegen::ir::Value,
) -> cranelift_codegen::ir::Value {
    let op_val = builder.ins().iconst(types::I64, binop_op_code);
    let int_kind = builder.ins().iconst(types::I64, HELPER_VAL_KIND_INT);
    let call = builder.ins().call(
        helper_refs.binop_general,
        &[op_val, int_kind, left, int_kind, right],
    );
    builder.inst_results(call)[0]
}

/// A numeric op of Int and Dec operands through `helper`, which writes a Dec
/// to the frame or returns an owned Err (a zero divisor).
#[allow(clippy::too_many_arguments)]
fn dec_numeric_binop(
    builder: &mut FunctionBuilder<'_>,
    ptr_ty: Type,
    helper: FuncRef,
    helper_refs: &JitHelperRefs,
    remap: &AHashMap<u32, usize>,
    registers: &[Place],
    register_kinds: &[Option<RawKind>],
    left: u32,
    right: u32,
    err_use: NumericErrUse,
) -> Result<(RawKind, cranelift_codegen::ir::Value, NumericExits), String> {
    let slot = builder.create_sized_stack_slot(StackSlotData::new(
        StackSlotKind::ExplicitSlot,
        mem::size_of::<D256>() as u32,
        3,
    ));
    let out_ptr = builder.ins().stack_addr(ptr_ty, slot, 0);
    let (left_tag, left_raw) =
        encode_numeric_operand(builder, remap, registers, register_kinds, left)?;
    let (right_tag, right_raw) =
        encode_numeric_operand(builder, remap, registers, register_kinds, right)?;
    let call = builder
        .ins()
        .call(helper, &[out_ptr, left_tag, left_raw, right_tag, right_raw]);
    let err_code = builder.inst_results(call)[0];

    let mut exits = NumericExits::default();
    if err_use == NumericErrUse::Unread {
        // Nothing reads the result: drop an Err.
        builder.ins().call(helper_refs.drop_owned_val, &[err_code]);
        return Ok((RawKind::Dec, out_ptr, exits));
    }
    let is_err = builder.ins().icmp_imm_s(
        cranelift_codegen::ir::condcodes::IntCC::NotEqual,
        err_code,
        0,
    );
    let ok_block = builder.create_block();
    let err_block = builder.create_block();
    builder.ins().brif(is_err, err_block, &[], ok_block, &[]);
    builder.switch_to_block(err_block);
    builder.seal_block(err_block);
    route_numeric_err(builder, helper_refs, err_code, err_use, &mut exits);
    builder.switch_to_block(ok_block);
    builder.seal_block(ok_block);
    Ok((RawKind::Dec, out_ptr, exits))
}

/// A core function of Ints that `numeric_binop` and its kin don't lower: more
/// than two of them, or `min` and `max` of any number. `None` for other
/// operands, or for a function with no inline form for these (`div`).
#[allow(clippy::too_many_arguments)]
fn lower_int_call(
    builder: &mut FunctionBuilder<'_>,
    helper_refs: &JitHelperRefs,
    remap: &AHashMap<u32, usize>,
    registers: &[Place],
    register_kinds: &[Option<RawKind>],
    core_call: KnownCoreCall,
    args_start: u32,
    args_count: u8,
    err_use: NumericErrUse,
) -> Result<Option<(RawKind, cranelift_codegen::ir::Value, NumericExits)>, String> {
    use KnownCoreCall::*;
    use cranelift_codegen::ir::condcodes::IntCC;
    let args: Vec<u32> = (args_start..args_start + u32::from(args_count)).collect();
    if args.len() < 2 {
        return Ok(None);
    }
    for arg in &args {
        if register_kind(remap, register_kinds, *arg)? != RawKind::Int {
            return Ok(None);
        }
    }
    let binop_op_code = match core_call {
        Add => Some(BINOP_ADD),
        Sub => Some(BINOP_SUB),
        Mul => Some(BINOP_MUL),
        _ => None,
    };
    if let Some(binop_op_code) = binop_op_code {
        let mut values = Vec::with_capacity(args.len());
        for arg in &args {
            values.push(registers[remap_reg(remap, *arg)?].get(builder));
        }
        return int_arithmetic_chain(builder, helper_refs, binop_op_code, &values, err_use)
            .map(Some);
    }
    if matches!(core_call, Min | Max) {
        let keeps_left = match core_call {
            Min => IntCC::SignedLessThan,
            _ => IntCC::SignedGreaterThan,
        };
        let mut result = registers[remap_reg(remap, args[0])?].get(builder);
        for arg in &args[1..] {
            let next = registers[remap_reg(remap, *arg)?].get(builder);
            let keep = builder.ins().icmp(keeps_left, result, next);
            result = builder.ins().select(keep, result, next);
        }
        return Ok(Some((RawKind::Int, result, NumericExits::default())));
    }
    let pair_holds = match core_call {
        Eq => IntCC::Equal,
        Ne => IntCC::NotEqual,
        Lt => IntCC::SignedLessThan,
        Lte => IntCC::SignedLessThanOrEqual,
        Gt => IntCC::SignedGreaterThan,
        Gte => IntCC::SignedGreaterThanOrEqual,
        _ => return Ok(None),
    };
    // Int comparisons can't fail, so no pair needs a branch: each is read.
    let mut result = None;
    for pair in args.windows(2) {
        let holds = int_compare(
            builder,
            remap,
            registers,
            register_kinds,
            pair[0],
            pair[1],
            pair_holds,
        )?;
        result = Some(match result {
            None => holds,
            // Values aren't all equal when any pair differs.
            Some(so_far) if core_call == Ne => builder.ins().bor(so_far, holds),
            Some(so_far) => builder.ins().band(so_far, holds),
        });
    }
    let result = result.ok_or("JIT comparison chain has no pairs")?;
    Ok(Some((RawKind::Bool, result, NumericExits::default())))
}

/// `add`, `sub` or `mul` of `values` from the left. As `numeric_binop` does
/// for two Ints: an Int unless the result is kept (`err_use`), where an
/// overflow's Err has to be a value, so the result is owned. An overflow at
/// any step is the Err of the whole call, which the later values don't reach.
fn int_arithmetic_chain(
    builder: &mut FunctionBuilder<'_>,
    helper_refs: &JitHelperRefs,
    binop_op_code: i64,
    values: &[cranelift_codegen::ir::Value],
    err_use: NumericErrUse,
) -> Result<(RawKind, cranelift_codegen::ir::Value, NumericExits), String> {
    let Some((first, rest)) = values.split_first() else {
        return Err("JIT Int arithmetic has no operands".to_string());
    };
    if err_use == NumericErrUse::Unread {
        // Nothing reads the result, so an overflow can't be seen.
        let mut result = *first;
        for next in rest {
            result = match binop_op_code {
                BINOP_ADD => builder.ins().iadd(result, *next),
                BINOP_SUB => builder.ins().isub(result, *next),
                BINOP_MUL => builder.ins().imul(result, *next),
                _ => return Err(format!("JIT Int arithmetic has no op {binop_op_code}")),
            };
        }
        return Ok((RawKind::Int, result, NumericExits::default()));
    }
    let kept = err_use == NumericErrUse::Kept;
    let checked_rest = if kept { &rest[..rest.len() - 1] } else { rest };
    // A kept result leaves every step at the same place, with its value.
    let merge = kept.then(|| (builder.create_block(), builder.declare_var(types::I64)));
    let mut exits = NumericExits::default();
    let mut result = *first;
    for next in checked_rest {
        let (value, overflow) = match binop_op_code {
            BINOP_ADD => builder.ins().sadd_overflow(result, *next),
            BINOP_SUB => builder.ins().ssub_overflow(result, *next),
            BINOP_MUL => builder.ins().smul_overflow(result, *next),
            _ => return Err(format!("JIT Int arithmetic has no op {binop_op_code}")),
        };
        let overflow_block = builder.create_block();
        let cont_block = builder.create_block();
        builder
            .ins()
            .brif(overflow, overflow_block, &[], cont_block, &[]);
        builder.switch_to_block(overflow_block);
        builder.seal_block(overflow_block);
        let err = int_op_err(builder, helper_refs, binop_op_code, result, *next);
        match merge {
            Some((block, var)) => {
                builder.def_var(var, err);
                builder.ins().jump(block, &[]);
            }
            None => route_numeric_err(builder, helper_refs, err, err_use, &mut exits),
        }
        builder.switch_to_block(cont_block);
        builder.seal_block(cont_block);
        result = value;
    }
    let Some((block, var)) = merge else {
        return Ok((RawKind::Int, result, exits));
    };
    // The interpreter's op makes the last step's owned value, or its Err.
    let last = *rest.last().ok_or("JIT Int arithmetic has one operand")?;
    let owned = int_op_err(builder, helper_refs, binop_op_code, result, last);
    builder.def_var(var, owned);
    builder.ins().jump(block, &[]);
    builder.switch_to_block(block);
    builder.seal_block(block);
    Ok((RawKind::OwnedVal, builder.use_var(var), exits))
}

/// `add`, `sub` or `mul`. Two Ints give an Int, and a Dec with either a Dec,
/// unless the result is kept (`err_use`), where an overflow's Err has to be a
/// value; an owned operand gives an owned result.
#[allow(clippy::too_many_arguments)]
fn numeric_binop(
    builder: &mut FunctionBuilder<'_>,
    ptr_ty: Type,
    helper: FuncRef,
    helper_refs: &JitHelperRefs,
    binop_op_code: i64,
    remap: &AHashMap<u32, usize>,
    registers: &[Place],
    register_kinds: &[Option<RawKind>],
    left: u32,
    right: u32,
    err_use: NumericErrUse,
) -> Result<(RawKind, cranelift_codegen::ir::Value, NumericExits), String> {
    let left_kind = register_kind(remap, register_kinds, left)?;
    let right_kind = register_kind(remap, register_kinds, right)?;
    if !matches!(left_kind, RawKind::Int | RawKind::Dec | RawKind::OwnedVal)
        || !matches!(right_kind, RawKind::Int | RawKind::Dec | RawKind::OwnedVal)
    {
        return Err("JIT arithmetic supports Int/Dec operands only".to_string());
    }
    let ints = left_kind == RawKind::Int && right_kind == RawKind::Int;
    if ints && err_use != NumericErrUse::Kept {
        let left_val = registers[remap_reg(remap, left)?].get(builder);
        let right_val = registers[remap_reg(remap, right)?].get(builder);
        if err_use == NumericErrUse::Unread {
            // Nothing reads the result, so an overflow can't be seen.
            let value = match binop_op_code {
                BINOP_ADD => builder.ins().iadd(left_val, right_val),
                BINOP_SUB => builder.ins().isub(left_val, right_val),
                BINOP_MUL => builder.ins().imul(left_val, right_val),
                _ => return Err(format!("JIT Int arithmetic has no op {binop_op_code}")),
            };
            return Ok((RawKind::Int, value, NumericExits::default()));
        }
        let (value, overflow) = match binop_op_code {
            BINOP_ADD => builder.ins().sadd_overflow(left_val, right_val),
            BINOP_SUB => builder.ins().ssub_overflow(left_val, right_val),
            BINOP_MUL => builder.ins().smul_overflow(left_val, right_val),
            _ => return Err(format!("JIT Int arithmetic has no op {binop_op_code}")),
        };
        let overflow_block = builder.create_block();
        let cont_block = builder.create_block();
        builder
            .ins()
            .brif(overflow, overflow_block, &[], cont_block, &[]);
        builder.switch_to_block(overflow_block);
        builder.seal_block(overflow_block);
        let err = int_op_err(builder, helper_refs, binop_op_code, left_val, right_val);
        let mut exits = NumericExits::default();
        route_numeric_err(builder, helper_refs, err, err_use, &mut exits);
        builder.switch_to_block(cont_block);
        builder.seal_block(cont_block);
        return Ok((RawKind::Int, value, exits));
    }
    if ints
        || err_use == NumericErrUse::Kept
        || left_kind == RawKind::OwnedVal
        || right_kind == RawKind::OwnedVal
    {
        return owned_numeric_binop(
            builder,
            helper_refs,
            binop_op_code,
            remap,
            registers,
            register_kinds,
            left,
            right,
        );
    }
    dec_numeric_binop(
        builder,
        ptr_ty,
        helper,
        helper_refs,
        remap,
        registers,
        register_kinds,
        left,
        right,
        err_use,
    )
}

/// `mod`. Two Ints give an Int, guarded against a zero divisor (on which
/// `srem` would trap), unless the result is kept (`err_use`), where the zero
/// divisor's Err has to be a value; an owned operand gives an owned result;
/// otherwise a Dec.
#[allow(clippy::too_many_arguments)]
fn numeric_binop_int_guarded(
    builder: &mut FunctionBuilder<'_>,
    ptr_ty: Type,
    helper: FuncRef,
    helper_refs: &JitHelperRefs,
    binop_op_code: i64,
    remap: &AHashMap<u32, usize>,
    registers: &[Place],
    register_kinds: &[Option<RawKind>],
    left: u32,
    right: u32,
    err_use: NumericErrUse,
) -> Result<(RawKind, cranelift_codegen::ir::Value, NumericExits), String> {
    let left_kind = register_kind(remap, register_kinds, left)?;
    let right_kind = register_kind(remap, register_kinds, right)?;
    if !matches!(left_kind, RawKind::Int | RawKind::Dec | RawKind::OwnedVal)
        || !matches!(right_kind, RawKind::Int | RawKind::Dec | RawKind::OwnedVal)
    {
        return Err("JIT arithmetic supports Int/Dec operands only".to_string());
    }
    let ints = left_kind == RawKind::Int && right_kind == RawKind::Int;
    if ints && err_use != NumericErrUse::Kept {
        let left_val = registers[remap_reg(remap, left)?].get(builder);
        let right_val = registers[remap_reg(remap, right)?].get(builder);
        let is_zero =
            builder
                .ins()
                .icmp_imm_s(cranelift_codegen::ir::condcodes::IntCC::Equal, right_val, 0);
        if err_use == NumericErrUse::Unread {
            // Nothing reads the result: a zero divisor only must not trap.
            let one = builder.ins().iconst(types::I64, 1);
            let divisor = builder.ins().select(is_zero, one, right_val);
            let value = builder.ins().srem(left_val, divisor);
            return Ok((RawKind::Int, value, NumericExits::default()));
        }
        let zero_block = builder.create_block();
        let cont_block = builder.create_block();
        builder
            .ins()
            .brif(is_zero, zero_block, &[], cont_block, &[]);
        builder.switch_to_block(zero_block);
        builder.seal_block(zero_block);
        let err = int_op_err(builder, helper_refs, binop_op_code, left_val, right_val);
        let mut exits = NumericExits::default();
        route_numeric_err(builder, helper_refs, err, err_use, &mut exits);
        builder.switch_to_block(cont_block);
        builder.seal_block(cont_block);
        // `i64::MIN % -1` is 0 here; srem traps only on a zero divisor.
        let value = builder.ins().srem(left_val, right_val);
        return Ok((RawKind::Int, value, exits));
    }
    if ints
        || err_use == NumericErrUse::Kept
        || left_kind == RawKind::OwnedVal
        || right_kind == RawKind::OwnedVal
    {
        return owned_numeric_binop(
            builder,
            helper_refs,
            binop_op_code,
            remap,
            registers,
            register_kinds,
            left,
            right,
        );
    }
    dec_numeric_binop(
        builder,
        ptr_ty,
        helper,
        helper_refs,
        remap,
        registers,
        register_kinds,
        left,
        right,
        err_use,
    )
}

/// `div`. Two Ints divide to an Int when they divide evenly and a Dec
/// otherwise, so their quotient is owned, as is one with an owned operand;
/// otherwise a Dec, unless the result is kept (`err_use`), where a zero
/// divisor's Err has to be a value.
#[allow(clippy::too_many_arguments)]
fn numeric_binop_dec_only(
    builder: &mut FunctionBuilder<'_>,
    ptr_ty: Type,
    helper: FuncRef,
    helper_refs: &JitHelperRefs,
    binop_op_code: i64,
    remap: &AHashMap<u32, usize>,
    registers: &[Place],
    register_kinds: &[Option<RawKind>],
    left: u32,
    right: u32,
    err_use: NumericErrUse,
) -> Result<(RawKind, cranelift_codegen::ir::Value, NumericExits), String> {
    let left_kind = register_kind(remap, register_kinds, left)?;
    let right_kind = register_kind(remap, register_kinds, right)?;
    if !matches!(left_kind, RawKind::Int | RawKind::Dec | RawKind::OwnedVal)
        || !matches!(right_kind, RawKind::Int | RawKind::Dec | RawKind::OwnedVal)
    {
        return Err("JIT arithmetic supports Int/Dec operands only".to_string());
    }
    if err_use == NumericErrUse::Kept
        || left_kind == RawKind::OwnedVal
        || right_kind == RawKind::OwnedVal
        || (left_kind == RawKind::Int && right_kind == RawKind::Int)
    {
        return owned_numeric_binop(
            builder,
            helper_refs,
            binop_op_code,
            remap,
            registers,
            register_kinds,
            left,
            right,
        );
    }
    dec_numeric_binop(
        builder,
        ptr_ty,
        helper,
        helper_refs,
        remap,
        registers,
        register_kinds,
        left,
        right,
        err_use,
    )
}

fn int_compare(
    builder: &mut FunctionBuilder<'_>,
    remap: &AHashMap<u32, usize>,
    registers: &[Place],
    register_kinds: &[Option<RawKind>],
    left: u32,
    right: u32,
    cc: cranelift_codegen::ir::condcodes::IntCC,
) -> Result<cranelift_codegen::ir::Value, String> {
    if register_kind(remap, register_kinds, left)? != RawKind::Int
        || register_kind(remap, register_kinds, right)? != RawKind::Int
    {
        return Err("JIT comparisons currently support Int operands only".to_string());
    }
    let left_val = registers[remap_reg(remap, left)?].get(builder);
    let right_val = registers[remap_reg(remap, right)?].get(builder);
    let cmp = builder.ins().icmp(cc, left_val, right_val);
    let one = builder.ins().iconst(types::I64, 1);
    let zero = builder.ins().iconst(types::I64, 0);
    Ok(builder.ins().select(cmp, one, zero))
}

#[allow(clippy::too_many_arguments)]
fn numeric_compare(
    builder: &mut FunctionBuilder<'_>,
    helper: FuncRef,
    helper_refs: &JitHelperRefs,
    cmp_op_code: i64,
    remap: &AHashMap<u32, usize>,
    registers: &[Place],
    register_kinds: &[Option<RawKind>],
    left: u32,
    right: u32,
    cc: cranelift_codegen::ir::condcodes::IntCC,
) -> Result<
    (
        RawKind,
        cranelift_codegen::ir::Value,
        Option<cranelift_codegen::ir::Block>,
    ),
    String,
> {
    let left_kind = register_kind(remap, register_kinds, left)?;
    let right_kind = register_kind(remap, register_kinds, right)?;
    if left_kind == RawKind::Int && right_kind == RawKind::Int {
        return Ok((
            RawKind::Bool,
            int_compare(builder, remap, registers, register_kinds, left, right, cc)?,
            None,
        ));
    }
    if !matches!(left_kind, RawKind::Int | RawKind::Dec | RawKind::OwnedVal)
        || !matches!(right_kind, RawKind::Int | RawKind::Dec | RawKind::OwnedVal)
    {
        return Err("JIT comparisons support Int/Dec operands only".to_string());
    }

    if left_kind == RawKind::OwnedVal || right_kind == RawKind::OwnedVal {
        let (left_tag, left_raw) =
            encode_helper_val_operand(builder, remap, registers, register_kinds, left)?;
        let (right_tag, right_raw) =
            encode_helper_val_operand(builder, remap, registers, register_kinds, right)?;
        let op_val = builder.ins().iconst(types::I64, cmp_op_code);
        // `ne` has an answer for any two values. An order may not, and only
        // an owned value can hold the Err it gives then.
        let (general, kind) = if cmp_op_code == CMP_OP_NE {
            (helper_refs.cmp_general, RawKind::Bool)
        } else {
            (helper_refs.order_general, RawKind::OwnedVal)
        };
        let call = builder
            .ins()
            .call(general, &[op_val, left_tag, left_raw, right_tag, right_raw]);
        let result = builder.inst_results(call)[0];
        let halt_block = emit_halt_check(builder, result);
        return Ok((kind, result, Some(halt_block)));
    }

    let (left_tag, left_raw) =
        encode_numeric_operand(builder, remap, registers, register_kinds, left)?;
    let (right_tag, right_raw) =
        encode_numeric_operand(builder, remap, registers, register_kinds, right)?;
    let call = builder
        .ins()
        .call(helper, &[left_tag, left_raw, right_tag, right_raw]);
    let result = builder.inst_results(call)[0];
    let halt_block = emit_halt_check(builder, result);
    Ok((RawKind::Bool, result, Some(halt_block)))
}

/// After a bare-bool comparison helper call, branch to a (caller-filled)
/// halt block when the helper returned `HALT_SENTINEL` — a Result.Err
/// operand tripped the strict-argument law. Emission continues in a fresh
/// continuation block; the returned block must be finished with
/// `emit_halt_return` by a method context that can clean up owned
/// registers.
/// Consuming an OwnedVal argument: halt on an Err, as an interpreted call
/// does. Returns the halt block the caller finishes with `emit_halt_return`.
fn emit_consume_check(
    builder: &mut FunctionBuilder<'_>,
    helper_refs: &JitHelperRefs,
    raw: cranelift_codegen::ir::Value,
    core: &str,
) -> cranelift_codegen::ir::Block {
    let name = baked_owned_val(Val::Str(core.into()));
    let name = builder.ins().iconst(types::I64, name);
    let call = builder
        .ins()
        .call(helper_refs.check_consumable, &[raw, name]);
    let checked = builder.inst_results(call)[0];
    emit_halt_check(builder, checked)
}

fn emit_halt_check(
    builder: &mut FunctionBuilder<'_>,
    result: cranelift_codegen::ir::Value,
) -> cranelift_codegen::ir::Block {
    let halt_block = builder.create_block();
    let cont_block = builder.create_block();
    let is_halt = builder.ins().icmp_imm_s(
        cranelift_codegen::ir::condcodes::IntCC::Equal,
        result,
        HALT_SENTINEL,
    );
    builder
        .ins()
        .brif(is_halt, halt_block, &[], cont_block, &[]);
    builder.switch_to_block(cont_block);
    builder.seal_block(cont_block);
    halt_block
}

#[allow(clippy::too_many_arguments)]
fn numeric_eq(
    builder: &mut FunctionBuilder<'_>,
    helper: FuncRef,
    general_helper: FuncRef,
    remap: &AHashMap<u32, usize>,
    registers: &[Place],
    register_kinds: &[Option<RawKind>],
    left: u32,
    right: u32,
) -> Result<
    (
        cranelift_codegen::ir::Value,
        Option<cranelift_codegen::ir::Block>,
    ),
    String,
> {
    let left_kind = register_kind(remap, register_kinds, left)?;
    let right_kind = register_kind(remap, register_kinds, right)?;
    if (left_kind == right_kind && !matches!(left_kind, RawKind::Dec | RawKind::OwnedVal))
        || matches!(
            (left_kind, right_kind),
            (RawKind::TypeTag, RawKind::StringConst) | (RawKind::StringConst, RawKind::TypeTag)
        )
    {
        let left_val = registers[remap_reg(remap, left)?].get(builder);
        let right_val = registers[remap_reg(remap, right)?].get(builder);
        let cmp = builder.ins().icmp(
            cranelift_codegen::ir::condcodes::IntCC::Equal,
            left_val,
            right_val,
        );
        let one = builder.ins().iconst(types::I64, 1);
        let zero = builder.ins().iconst(types::I64, 0);
        return Ok((builder.ins().select(cmp, one, zero), None));
    }
    if !matches!(left_kind, RawKind::Int | RawKind::Dec)
        || !matches!(right_kind, RawKind::Int | RawKind::Dec)
    {
        let left_raw_v = registers[remap_reg(remap, left)?].get(builder);
        let right_raw_v = registers[remap_reg(remap, right)?].get(builder);
        let (eff_left_kind, eff_left_raw) =
            normalize_for_trampoline(builder, left_kind, left_raw_v);
        let (eff_right_kind, eff_right_raw) =
            normalize_for_trampoline(builder, right_kind, right_raw_v);
        let left_tag = builder
            .ins()
            .iconst(types::I64, helper_value_kind(eff_left_kind));
        let right_tag = builder
            .ins()
            .iconst(types::I64, helper_value_kind(eff_right_kind));
        let left_raw = eff_left_raw;
        let right_raw = eff_right_raw;
        let call = builder
            .ins()
            .call(general_helper, &[left_tag, left_raw, right_tag, right_raw]);
        let result = builder.inst_results(call)[0];
        let halt_block = emit_halt_check(builder, result);
        return Ok((result, Some(halt_block)));
    }
    let (left_tag, left_raw) =
        encode_numeric_operand(builder, remap, registers, register_kinds, left)?;
    let (right_tag, right_raw) =
        encode_numeric_operand(builder, remap, registers, register_kinds, right)?;
    let call = builder
        .ins()
        .call(helper, &[left_tag, left_raw, right_tag, right_raw]);
    let result = builder.inst_results(call)[0];
    let halt_block = emit_halt_check(builder, result);
    Ok((result, Some(halt_block)))
}

/// `Instruction::Eq`: whether two values are the same value, compared as
/// they are, as the interpreter's `Eq` does (`Val`'s equality: an Int and a
/// Dec differ, a Result is never unwrapped). Two raw scalars of one kind,
/// or two type tokens, compare directly; anything else goes to
/// `hot_jit_eq_value`.
fn value_eq(
    builder: &mut FunctionBuilder<'_>,
    helper: FuncRef,
    remap: &AHashMap<u32, usize>,
    registers: &[Place],
    register_kinds: &[Option<RawKind>],
    left: u32,
    right: u32,
) -> Result<cranelift_codegen::ir::Value, String> {
    let is_token = |kind: RawKind| matches!(kind, RawKind::TypeTag | RawKind::StringConst);
    let left_kind = register_kind(remap, register_kinds, left)?;
    let right_kind = register_kind(remap, register_kinds, right)?;
    let left_raw = registers[remap_reg(remap, left)?].get(builder);
    let right_raw = registers[remap_reg(remap, right)?].get(builder);
    if (left_kind == right_kind && !matches!(left_kind, RawKind::Dec | RawKind::OwnedVal))
        || (is_token(left_kind) && is_token(right_kind))
    {
        let cmp = builder.ins().icmp(
            cranelift_codegen::ir::condcodes::IntCC::Equal,
            left_raw,
            right_raw,
        );
        let one = builder.ins().iconst(types::I64, 1);
        let zero = builder.ins().iconst(types::I64, 0);
        return Ok(builder.ins().select(cmp, one, zero));
    }
    let tag = |kind: RawKind| {
        if is_token(kind) {
            HELPER_VAL_KIND_TYPE_TOKEN
        } else {
            helper_value_kind(kind)
        }
    };
    let left_tag = builder.ins().iconst(types::I64, tag(left_kind));
    let right_tag = builder.ins().iconst(types::I64, tag(right_kind));
    let call = builder
        .ins()
        .call(helper, &[left_tag, left_raw, right_tag, right_raw]);
    Ok(builder.inst_results(call)[0])
}

/// Promote a typed JIT value to an OwnedVal via the promote_to_owned trampoline.
fn promote_to_owned(
    builder: &mut FunctionBuilder<'_>,
    helper_refs: &JitHelperRefs,
    kind: RawKind,
    raw: cranelift_codegen::ir::Value,
) -> Result<cranelift_codegen::ir::Value, String> {
    if kind == RawKind::OwnedVal {
        return Ok(raw);
    }
    let tag = builder.ins().iconst(types::I64, helper_value_kind(kind));
    let call = builder
        .ins()
        .call(helper_refs.promote_to_owned, &[tag, raw]);
    Ok(builder.inst_results(call)[0])
}

fn encode_helper_val_operand(
    builder: &mut FunctionBuilder<'_>,
    remap: &AHashMap<u32, usize>,
    registers: &[Place],
    register_kinds: &[Option<RawKind>],
    reg: u32,
) -> Result<(cranelift_codegen::ir::Value, cranelift_codegen::ir::Value), String> {
    let kind = register_kind(remap, register_kinds, reg)?;
    let raw = registers[remap_reg(remap, reg)?].get(builder);
    let tag = helper_value_kind(kind);
    Ok((builder.ins().iconst(types::I64, tag), raw))
}

fn encode_numeric_operand(
    builder: &mut FunctionBuilder<'_>,
    remap: &AHashMap<u32, usize>,
    registers: &[Place],
    register_kinds: &[Option<RawKind>],
    reg: u32,
) -> Result<(cranelift_codegen::ir::Value, cranelift_codegen::ir::Value), String> {
    let kind = register_kind(remap, register_kinds, reg)?;
    let raw = registers[remap_reg(remap, reg)?].get(builder);
    match kind {
        RawKind::Int => Ok((builder.ins().iconst(types::I64, NUMERIC_KIND_INT), raw)),
        RawKind::Dec => Ok((builder.ins().iconst(types::I64, NUMERIC_KIND_DEC), raw)),
        RawKind::OwnedVal => Ok((builder.ins().iconst(types::I64, NUMERIC_KIND_OWNED), raw)),
        RawKind::Bool => Err("Boolean values are not valid numeric operands".to_string()),
        RawKind::Null => Err("Null values are not valid numeric operands".to_string()),
        RawKind::TypeTag | RawKind::StringConst => {
            Err("Type-tag values are not valid numeric operands".to_string())
        }
    }
}

fn truthy_value(
    builder: &mut FunctionBuilder<'_>,
    helper_refs: &JitHelperRefs,
    remap: &AHashMap<u32, usize>,
    registers: &[Place],
    register_kinds: &[Option<RawKind>],
    reg: u32,
) -> Result<cranelift_codegen::ir::Value, String> {
    let raw = registers[remap_reg(remap, reg)?].get(builder);
    match register_kind(remap, register_kinds, reg)? {
        RawKind::Bool => {
            Ok(builder
                .ins()
                .icmp_imm_s(cranelift_codegen::ir::condcodes::IntCC::NotEqual, raw, 0))
        }
        // Ints, type tags, and interned strings are never falsy
        // (Val::is_truthy: only false, null, and Err are) — including 0
        // and "". Mirrors the constant-true Dec arm below.
        RawKind::Int | RawKind::TypeTag | RawKind::StringConst => {
            let one = builder.ins().iconst(types::I64, 1);
            Ok(builder
                .ins()
                .icmp_imm_s(cranelift_codegen::ir::condcodes::IntCC::NotEqual, one, 0))
        }
        RawKind::Dec => {
            let one = builder.ins().iconst(types::I64, 1);
            Ok(builder
                .ins()
                .icmp_imm_s(cranelift_codegen::ir::condcodes::IntCC::NotEqual, one, 0))
        }
        RawKind::Null => {
            Ok(builder
                .ins()
                .icmp_imm_s(cranelift_codegen::ir::condcodes::IntCC::NotEqual, raw, 0))
        }
        RawKind::OwnedVal => {
            let kind = builder.ins().iconst(types::I64, HELPER_VAL_KIND_OWNED);
            let call = builder.ins().call(helper_refs.truthy_general, &[kind, raw]);
            let truthy = builder.inst_results(call)[0];
            Ok(builder.ins().icmp_imm_s(
                cranelift_codegen::ir::condcodes::IntCC::NotEqual,
                truthy,
                0,
            ))
        }
    }
}

/// Compile a LambdaInfo thunk's instructions inline into the body `parent` is
/// compiling. The thunk's `Return` instruction writes to `result_var` and jumps
/// to `merge_block`; what else the thunk made is released there. Capture
/// variables are resolved from the parent's `locals` map. `returned_use` is
/// what returning a value from the thunk amounts to.
/// Returns the RawKind of the thunk's result, or Err if the thunk body can't be compiled.
fn compile_thunk_inline(
    builder: &mut FunctionBuilder<'_>,
    parent: &EmitCtx<'_>,
    lambda: &crate::lang::bytecode::LambdaInfo,
    result_var: Variable,
    merge_block: cranelift_codegen::ir::Block,
    returned_use: NumericErrUse,
) -> Result<RawKind, String> {
    let program = parent.program;
    let helper_refs = &parent.helper_refs;
    let parent_locals = &parent.locals;
    let instructions = &lambda.instructions;
    if instructions.is_empty() {
        return Err("Empty thunk body".to_string());
    }

    let used_regs = collect_used_registers(instructions);
    let remap: AHashMap<u32, usize> = used_regs
        .iter()
        .enumerate()
        .map(|(idx, &reg)| (reg, idx))
        .collect();
    let register_count = remap.len();

    let thunk_entry = builder.create_block();
    let blocks: Vec<cranelift_codegen::ir::Block> = (0..instructions.len())
        .map(|_| builder.create_block())
        .collect();

    builder.ins().jump(thunk_entry, &[]);
    builder.switch_to_block(thunk_entry);
    builder.seal_block(thunk_entry);

    let frame = Rc::clone(&parent.frame);
    let mut registers = Vec::with_capacity(register_count);
    let register_kinds: Vec<Option<RawKind>> = vec![None; register_count];
    let zero = frame
        .exits
        .is_none()
        .then(|| builder.ins().iconst(types::I64, 0));
    for _ in 0..register_count {
        let place = frame.place(builder);
        if let Some(zero) = zero {
            place.set(builder, zero);
        }
        registers.push(place);
    }

    let mut ctx = EmitCtx {
        program,
        function_id: parent.function_id,
        signature: parent.signature,
        ptr_ty: parent.ptr_ty,
        self_func_ref: parent.self_func_ref,
        helper_refs: parent.helper_refs,
        arg_layout: parent.arg_layout.clone(),
        expected_return_kind: parent.expected_return_kind,
        blocks,
        remap,
        registers,
        register_kinds,
        compile_time_owned: std::collections::HashSet::new(),
        locals: parent_locals.clone(),
        thunk_registry: AHashMap::new(),
        // The thunk's body is a scope of its own: a binding there of one of
        // the caller's names leaves the caller's binding as it was.
        scope_snapshots: parent
            .scope_snapshots
            .iter()
            .chain([parent_locals])
            .cloned()
            .collect(),
        open_accumulators: Vec::new(),
        outer_held: parent
            .owned_registers()
            .map(|idx| parent.registers[idx])
            .chain(parent.open_accumulators.iter().copied())
            .chain(parent.outer_held.iter().copied())
            .collect(),
        frame,
        only_computes: parent.only_computes,
        error_capture_active: false,
        relies_on_expected_return: false,
        function_body: false,
        returned_use,
        call_scope: parent.call_scope,
        call_frame: parent.call_frame,
        // An inlined thunk's instructions aren't the body's the plan is for.
        moves: &[],
        planned: &[],
        emptied: Vec::new(),
    };

    let mut return_kind: Option<RawKind> = None;

    let cancel_budget = builder.declare_var(types::I32);
    // VM entry samples ordinary calls. Tail loops count their iterations in
    // this local counter, and direct self-calls, which bypass the VM's
    // dispatch, sample by depth (see `emit_self_call_cancel_poll`). A
    // recursive call makes no helper call on entry: polling on every entry
    // cost a third of a recursive call.
    let initial_budget = builder.ins().iconst(types::I32, FIRST_CANCEL_POLL);
    builder.def_var(cancel_budget, initial_budget);
    builder.ins().jump(ctx.blocks[0], &[]);

    for (ip, instruction) in instructions.iter().enumerate() {
        builder.switch_to_block(ctx.blocks[ip]);
        // Self-tail calls jump back to block zero; ordinary self-calls enter
        // here too. Poll even when the entire loop has been lowered to raw IR.
        if ip == 0 {
            let budget = builder.use_var(cancel_budget);
            let poll = builder.create_block();
            let resume = builder.create_block();
            let due =
                builder
                    .ins()
                    .icmp_imm_s(cranelift_codegen::ir::condcodes::IntCC::Equal, budget, 0);
            let next = builder.ins().iadd_imm_s(budget, -1);
            builder.def_var(cancel_budget, next);
            builder.ins().brif(due, poll, &[], resume, &[]);
            builder.switch_to_block(poll);
            builder.seal_block(poll);
            let reset = builder.ins().iconst(types::I32, CANCEL_POLL_INTERVAL);
            builder.def_var(cancel_budget, reset);
            let call = builder.ins().call(ctx.helper_refs.poll_cancel, &[]);
            let result = builder.inst_results(call)[0];
            let halt = emit_halt_check(builder, result);
            let checked = builder.current_block().unwrap();
            ctx.emit_halt_return(builder, halt);
            builder.switch_to_block(checked);
            builder.ins().jump(resume, &[]);
            builder.switch_to_block(resume);
            builder.seal_block(resume);
        }

        match ctx.emit_instruction(builder, ip, instruction, instructions)? {
            EmitResult::Handled => continue,
            EmitResult::Unhandled => {}
        }

        match instruction {
            Instruction::CallUserFunction {
                dest,
                args_start,
                args_count,
                ..
            } => {
                ctx.emit_self_call(builder, ip, *dest, *args_start, *args_count, instructions)?;
            }
            Instruction::ReturnIfErr { src } => match ctx.emit_err_check(builder, ip, *src)? {
                None => {}
                Some((error_block, error_raw)) => {
                    builder.switch_to_block(error_block);
                    builder.seal_block(error_block);
                    let error_kind = ctx.register_kind(*src)?;
                    let owned_error = if error_kind == RawKind::OwnedVal {
                        clone_owned_raw(builder, helper_refs, error_raw)
                    } else {
                        error_raw
                    };
                    builder.def_var(result_var, owned_error);
                    set_thunk_kind(&mut return_kind, RawKind::OwnedVal)?;
                    ctx.emit_drop_scope_locals(builder, parent_locals);
                    ctx.emit_drop_registers(builder);
                    builder.ins().jump(merge_block, &[]);
                }
            },
            Instruction::Return { value } => {
                let kind = ctx.register_kind(*value)?;
                let val = ctx.reg_value(builder, *value)?;
                let (kind, val) = match kind {
                    RawKind::OwnedVal => (
                        RawKind::OwnedVal,
                        clone_owned_raw(builder, helper_refs, val),
                    ),
                    RawKind::TypeTag | RawKind::StringConst => (
                        RawKind::OwnedVal,
                        promote_to_owned(builder, helper_refs, kind, val)?,
                    ),
                    _ => (kind, val),
                };
                builder.def_var(result_var, val);
                set_thunk_kind(&mut return_kind, kind)?;
                ctx.emit_drop_scope_locals(builder, parent_locals);
                ctx.emit_drop_registers(builder);
                builder.ins().jump(merge_block, &[]);
            }
            _ => {
                return Err(format!(
                    "Unsupported instruction in thunk: {:?}",
                    std::mem::discriminant(instruction)
                ));
            }
        }
    }

    for block in &ctx.blocks {
        if !builder.func.stencil.layout.is_block_inserted(*block) {
            builder.switch_to_block(*block);
            builder.ins().jump(merge_block, &[]);
        }
        builder.seal_block(*block);
    }

    return_kind.ok_or_else(|| "Thunk body has no Return instruction".to_string())
}

/// Note the kind an inlined thunk leaves in its result: one kind, whichever
/// way it ends.
fn set_thunk_kind(return_kind: &mut Option<RawKind>, kind: RawKind) -> Result<(), String> {
    match return_kind.replace(kind) {
        Some(existing) if existing != kind => Err(kind_bailout(format!(
            "a lazy argument gives {existing:?} and {kind:?}"
        ))),
        _ => Ok(()),
    }
}

/// How an argument of a self call meets the parameter compiled for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ArgFit {
    /// Both raw, of the same kind.
    Raw,
    /// Both owned values.
    Owned,
    /// A raw value for an owned parameter.
    Boxed,
    /// An owned value for a raw parameter, unboxed if it holds that type.
    Unboxed,
}

/// A value per argument that needed preparing, and the block for a call that
/// has to go through the VM (see `prepare_self_call_args`).
type PreparedArgs = (
    Vec<Option<cranelift_codegen::ir::Value>>,
    Option<cranelift_codegen::ir::Block>,
);

/// The implicit arrows that can reach a parameter, known when the function is
/// compiled so that a compiled loop only pays for the check it needs.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ParamArrows {
    /// No arrow has this parameter's type as its target.
    None,
    /// A builtin type: only a tagged value can get an arrow.
    FromTagged,
    /// A custom type: any value can.
    FromAny,
}

/// How the VM traces its calls.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CallTracing {
    #[default]
    Off,
    /// Each call makes a record, so compiled code leaves even its calls of
    /// itself to the VM, and tells it of the inline flows it enters.
    Recording,
    /// The run records no more calls and only counts them (see
    /// [`crate::lang::emitter::CallCap`]). Compiled code counts its own.
    Counting,
}

/// What the VM knows of the names a call can reach beyond the caller's own
/// frame: the namespaces' bindings and the core functions. Compiled code
/// resolves a call name through them as the interpreter does (see
/// [`CallScope::resolve`]). Without them (`Default`), every unqualified call
/// goes through the VM by name.
#[derive(Clone, Copy, Default)]
pub struct CallNames<'a> {
    /// What a self tail call can need for each parameter (see
    /// [`CallNames::param_arrows`]).
    param_arrows: &'a [ParamArrows],
    namespace_variables: Option<&'a crate::lang::runtime::vm::NamespaceVars>,
    core_functions: Option<&'a indexmap::IndexMap<String, FunctionId>>,
    native_shadows: Option<&'a crate::lang::runtime::native_core::NativeCoreShadows>,
    /// See [`CallNames::tracing`].
    tracing: CallTracing,
    /// Pipeline fusion is on (see [`CallNames::fusing`]).
    fusing: bool,
}

impl<'a> CallNames<'a> {
    pub fn new(
        namespace_variables: &'a crate::lang::runtime::vm::NamespaceVars,
        core_functions: &'a indexmap::IndexMap<String, FunctionId>,
        native_shadows: &'a crate::lang::runtime::native_core::NativeCoreShadows,
    ) -> Self {
        Self {
            param_arrows: &[],
            namespace_variables: Some(namespace_variables),
            core_functions: Some(core_functions),
            native_shadows: Some(native_shadows),
            tracing: CallTracing::Off,
            fusing: false,
        }
    }

    /// The implicit arrows that can reach each parameter of the function being
    /// compiled. A loop passes an argument straight on when none can.
    pub fn param_arrows(self, param_arrows: &'a [ParamArrows]) -> Self {
        Self {
            param_arrows,
            ..self
        }
    }

    /// How the VM traces its calls.
    pub fn tracing(self, tracing: CallTracing) -> Self {
        Self { tracing, ..self }
    }

    /// Whether pipeline fusion is on: then compiled code tries a fused run of
    /// each pipeline before its stages, as the interpreter does.
    fn fusing(self, fusing: bool) -> Self {
        Self { fusing, ..self }
    }

    /// Where the code of `function` (the function with id `function_id`)
    /// makes its calls.
    fn scope_of(
        self,
        program: &BytecodeProgram,
        function_id: FunctionId,
        function: &'a FunctionInfo,
    ) -> CallScope<'a> {
        CallScope {
            names: self,
            namespace: &function.namespace,
            local_function: program.local_functions.contains(&function_id),
        }
    }
}

/// Where a body makes its calls: the namespace it was defined in, and the
/// names the VM resolves there.
#[derive(Clone, Copy)]
struct CallScope<'a> {
    names: CallNames<'a>,
    namespace: &'a str,
    /// A function defined in another function's body, whose lookups go on
    /// into its definer's locals.
    local_function: bool,
}

impl CallScope<'_> {
    /// How the VM traces calls, for code that depends on it.
    fn tracing(&self) -> CallTracing {
        COMPILE_READ_TRACING.set(true);
        self.names.tracing
    }

    /// Whether the body calls itself natively, rather than through the VM
    /// (see [`CallTracing::Recording`]).
    fn native_self_calls(&self) -> bool {
        self.tracing() != CallTracing::Recording
    }

    /// Whether the body's pipelines run fused, as they do in the interpreter:
    /// fusion runs its stages and their operations natively, so a namespace
    /// that reaches another function by one of their names runs them as written.
    fn fuses_pipelines(&self) -> bool {
        self.names.fusing
            && !self
                .names
                .native_shadows
                .is_some_and(|shadows| shadows.shadows_fusion(self.namespace))
    }

    /// Whether the body traces its inline flows, as the interpreter does
    /// when the VM records calls.
    fn traces_flows(&self) -> bool {
        self.tracing() == CallTracing::Recording
    }

    /// Whether the body counts its calls of itself and its inline flows.
    fn counts_calls(&self) -> bool {
        self.names.tracing == CallTracing::Counting
    }

    /// The function a call by `name` with `arity` arguments reaches, when it
    /// is known before the call runs; `None` when the call has to go through
    /// the VM by name.
    ///
    /// A qualified name is that function. An unqualified one resolves as the
    /// interpreter's lookup does: the caller's locals (which the emitter
    /// handles before this), then a binding of the name in the caller's
    /// namespace (a variable, an alias, an import or a top-level lambda),
    /// then a core function. Only the core function is known here, and only
    /// when the namespace doesn't bind the name. A local function's lookups
    /// also reach its definer's locals, which compiled code can't see.
    fn resolve(&self, program: &BytecodeProgram, name: &str, arity: u8) -> Option<usize> {
        if name.starts_with("::") {
            // A call no overload of the name takes goes through the VM by
            // name, which reports it as the interpreter does, rather than to
            // a function given the wrong number of arguments.
            return find_function_exact(program, name, Some(arity))
                .filter(|&index| takes_arg_count(&program.functions[index], arity));
        }
        if self.local_function || self.namespace_binds(program, name) {
            return None;
        }
        let core_name =
            crate::lang::runtime::vm::core_function_name(self.names.core_functions?, name)?;
        find_function_exact(program, core_name, Some(arity))
            .filter(|&index| takes_arg_count(&program.functions[index], arity))
    }

    /// Whether a bare call to the core function `name`, which the emitter
    /// would compile inline, reaches another function here (see
    /// [`NativeCoreShadows`](crate::lang::runtime::native_core::NativeCoreShadows)).
    fn shadows_native(&self, name: &str) -> bool {
        !name.starts_with("::")
            && self
                .names
                .native_shadows
                .is_some_and(|shadows| shadows.shadows(self.namespace, name))
    }

    /// Whether the caller's namespace binds `name`: as the VM holds its
    /// variables now, or as the program declares them (aliases and imports
    /// included).
    fn namespace_binds(&self, program: &BytecodeProgram, name: &str) -> bool {
        let binds = self
            .names
            .namespace_variables
            .and_then(|namespaces| namespaces.get(self.namespace))
            .is_some_and(|variables| variables.contains_key(name))
            || program
                .namespaces
                .namespaces
                .get(self.namespace)
                .is_some_and(|namespace| namespace.variables.contains_key(name));
        // The code being compiled is good for another VM running the
        // program only if the name is unbound there too.
        if !binds {
            COMPILE_UNBOUND_NAMES.with(|unbound| {
                let mut unbound = unbound.borrow_mut();
                if !unbound
                    .iter()
                    .any(|(namespace, other)| namespace == self.namespace && other == name)
                {
                    unbound.push((self.namespace.to_string(), name.to_string()));
                }
            });
        }
        binds
    }
}

/// Whether `function` takes `count` arguments: its own number, or for one
/// with a rest parameter, at least the parameters before it, as the VM's
/// lookup by name requires. A call passing fewer goes through the VM, which
/// reports it as the interpreter does.
fn takes_arg_count(function: &crate::lang::bytecode::FunctionInfo, count: u8) -> bool {
    function.arity == count
        || (function.is_variadic && count as usize + 1 >= function.arity as usize)
}

/// When `arity` is provided, prefer the overload that matches the arg count:
/// one of exactly that many parameters, as the interpreter's lookup by name
/// prefers, then one whose rest parameter takes them, whichever comes first.
/// Find a function by exact qualified name match, optionally filtering by arity.
/// Only matches functions whose name is exactly `name`. No fuzzy suffix matching.
fn find_function_exact(program: &BytecodeProgram, name: &str, arity: Option<u8>) -> Option<usize> {
    let mut first_match = None;
    let mut rest_match = None;
    for (i, f) in program.functions.iter().enumerate() {
        if f.name == name {
            if let Some(a) = arity {
                if !f.is_variadic && f.arity == a {
                    return Some(i);
                }
                if rest_match.is_none() && takes_arg_count(f, a) {
                    rest_match = Some(i);
                }
            } else {
                return Some(i);
            }
            if first_match.is_none() {
                first_match = Some(i);
            }
        }
    }
    rest_match.or(first_match)
}

/// Try to inline a lazy branch-selector call.
///
/// This is intentionally keyed to bytecode shape rather than function name:
/// one eager selector parameter followed by one or two lazy thunk parameters.
/// Returns Some((kind, value)) if inlining succeeded, None if not applicable.
fn try_inline_lazy_branch_call(
    builder: &mut FunctionBuilder<'_>,
    parent: &EmitCtx<'_>,
    called_function_id: u32,
    args_start: u32,
    args_count: u8,
    // How the call's result is used: what returning a value from a branch
    // amounts to.
    result_use: NumericErrUse,
) -> Result<Option<(RawKind, cranelift_codegen::ir::Value)>, String> {
    let program = parent.program;
    let thunk_registry = &parent.thunk_registry;
    let helper_refs = &parent.helper_refs;
    let callee = match program.functions.get(called_function_id as usize) {
        Some(f) => f,
        None => return Ok(None),
    };
    let count = usize::from(args_count);

    // Check if this function has lazy params with thunk args in the registry.
    let lazy_params = &callee.lazy_params;
    if lazy_params.is_empty() || !lazy_params.iter().any(|&lp| lp) {
        return Ok(None);
    }
    if !is_known_lazy_branch_selector(callee) {
        return Ok(None);
    }
    // A same-arity sibling is chosen at run time by the argument types (see
    // `VirtualMachine::overload_for_args`), which an inlined body would skip.
    if program.functions.iter().enumerate().any(|(id, f)| {
        id != called_function_id as usize
            && !f.is_variadic
            && f.arity == callee.arity
            && f.name == callee.name
    }) {
        return Ok(None);
    }

    // Identify: branch-selector pattern (selector, lazy then) or
    // (selector, lazy then, lazy else). The selector must not be a thunk;
    // lazy branches must be thunk registers. This does not require the
    // callee to be named `if`.
    if (2..=3).contains(&count)
        && (lazy_params.len() >= count)
        && !lazy_params[0]
        && lazy_params[1]
        && (count < 3 || lazy_params[2])
    {
        let pred_reg = args_start;
        let then_reg = args_start + 1;
        let else_reg = if count == 3 {
            Some(args_start + 2)
        } else {
            None
        };

        let then_thunk = match thunk_registry.get(&then_reg) {
            Some(t) => t,
            None => return Ok(None),
        };
        let else_thunk = match else_reg {
            Some(er) => match thunk_registry.get(&er) {
                Some(t) => Some(t),
                None => return Ok(None),
            },
            None => None,
        };

        let cond = truthy_value(
            builder,
            helper_refs,
            &parent.remap,
            &parent.registers,
            &parent.register_kinds,
            pred_reg,
        )?;

        // Use intermediate merge blocks so we can promote types if branches differ.
        let then_block = builder.create_block();
        let else_block = builder.create_block();
        let then_merge = builder.create_block();
        let else_merge = builder.create_block();
        let final_merge = builder.create_block();

        let result_var = builder.declare_var(types::I64);
        let zero = builder.ins().iconst(types::I64, 0);
        builder.def_var(result_var, zero);

        builder.ins().brif(cond, then_block, &[], else_block, &[]);

        // Compile then-branch (writes to result_var, jumps to then_merge)
        builder.switch_to_block(then_block);
        let then_kind = compile_thunk_inline(
            builder, parent, then_thunk, result_var, then_merge, result_use,
        )?;

        // Compile else-branch (writes to result_var, jumps to else_merge)
        builder.switch_to_block(else_block);
        let else_kind = if let Some(else_t) = else_thunk {
            compile_thunk_inline(builder, parent, else_t, result_var, else_merge, result_use)?
        } else {
            builder.def_var(result_var, zero);
            builder.ins().jump(else_merge, &[]);
            RawKind::Null
        };

        let merged_kind = if then_kind == else_kind {
            then_kind
        } else {
            RawKind::OwnedVal
        };

        // then_merge: promote if needed, then jump to final_merge
        builder.seal_block(then_block);
        builder.switch_to_block(then_merge);
        builder.seal_block(then_merge);
        if merged_kind == RawKind::OwnedVal && then_kind != RawKind::OwnedVal {
            let v = builder.use_var(result_var);
            let promoted = promote_to_owned(builder, helper_refs, then_kind, v)?;
            builder.def_var(result_var, promoted);
        }
        builder.ins().jump(final_merge, &[]);

        // else_merge: promote if needed, then jump to final_merge
        builder.seal_block(else_block);
        builder.switch_to_block(else_merge);
        builder.seal_block(else_merge);
        if merged_kind == RawKind::OwnedVal && else_kind != RawKind::OwnedVal {
            let v = builder.use_var(result_var);
            let promoted = promote_to_owned(builder, helper_refs, else_kind, v)?;
            builder.def_var(result_var, promoted);
        }
        builder.ins().jump(final_merge, &[]);

        builder.switch_to_block(final_merge);
        builder.seal_block(final_merge);

        let result_val = builder.use_var(result_var);
        return Ok(Some((merged_kind, result_val)));
    }

    Ok(None)
}

fn is_known_lazy_branch_selector(callee: &FunctionInfo) -> bool {
    callee.name == "::hot::bool/if"
        && callee.arity == 3
        && callee.lazy_params == [false, true, true]
}

#[cfg(test)]
mod tests {
    use super::{
        CallNames, JitAvailability, JitConfig, JitMode, JitRuntimeState, JitTypeTag, TypeSig,
        compile_supported_function,
    };
    use crate::lang::Engine;
    use crate::lang::ast::HotAst;
    use crate::lang::ast::Program;
    use crate::lang::bytecode::FunctionId;
    use crate::lang::bytecode::{
        BytecodeProgram, Constant, FlowResultModifier, FlowType, FunctionInfo, Instruction,
    };
    use crate::lang::compiler::core_registry::CoreVariableRegistry;
    use crate::lang::engine::CompilationArtifacts;
    use crate::lang::runtime::vm::VirtualMachine;
    use crate::val;
    use crate::val::Val;
    use crate::val::ValIndexMap;
    use ahash::AHashMap;
    use fastnum::{D256, decimal::Context};
    use indexmap::IndexMap;
    use std::sync::Arc;

    #[test]
    fn type_sig_tracks_typed_maps() {
        let args = vec![
            val!(1),
            val!({"$type": "::app/User", "name": "A"}),
            val!(true),
        ];

        let sig = TypeSig::from_args(&args);
        assert_eq!(sig.arity, 3);
        assert_eq!(sig.args[0], JitTypeTag::Int);
        assert_eq!(sig.args[1], JitTypeTag::TypedMap("::app/User".to_string()));
        assert_eq!(sig.args[2], JitTypeTag::Bool);
    }

    #[test]
    fn jit_config_defaults_to_enabled_on_supported_platform() {
        let conf = val!({});
        let cfg = JitConfig::from_conf(&conf);
        let status = super::CodeMemoryStatus::detect();
        if status.availability == JitAvailability::Unsupported {
            assert_eq!(cfg.mode, JitMode::Disabled);
        } else {
            assert_eq!(cfg.mode, JitMode::Enabled);
        }
        assert_eq!(cfg.threshold, 100);
    }

    #[test]
    fn jit_config_disabled_via_conf() {
        let conf = val!({"jit": {"mode": "disabled"}});
        let cfg = JitConfig::from_conf(&conf);
        assert_eq!(cfg.mode, JitMode::Disabled);
    }

    #[test]
    fn a_large_function_takes_more_calls_to_compile() {
        let config = JitConfig::default();
        assert_eq!(config.calls_before_compiling(10), 100);
        assert_eq!(config.calls_before_compiling(128), 100);
        assert_eq!(config.calls_before_compiling(1280), 1000);
        let at_once = JitConfig {
            threshold: 1,
            ..JitConfig::default()
        };
        assert_eq!(at_once.calls_before_compiling(1280), 1);

        let mut jit = JitRuntimeState::new(1, &Val::map_empty());
        let args = [Val::Int(1)];
        for call in 1..=300 {
            jit.record_call(0, 384, &args);
            assert_eq!(jit.should_compile_now(0, &args), call >= 300, "{call}");
        }
    }

    #[test]
    fn jit_config_respects_threshold_from_conf() {
        let conf = val!({"jit": {"mode": "enabled", "threshold": 50}});
        let cfg = JitConfig::from_conf(&conf);
        assert_eq!(cfg.threshold, 50);
    }

    #[test]
    fn jit_config_fallback_from_plain_jit_key() {
        let conf = val!({"jit": "disabled"});
        let cfg = JitConfig::from_conf(&conf);
        assert_eq!(cfg.mode, JitMode::Disabled);
    }

    #[test]
    fn code_memory_status_detects_known_targets() {
        let status = super::CodeMemoryStatus::detect();
        assert!(matches!(
            status.availability,
            JitAvailability::Unsupported
                | JitAvailability::Experimental
                | JitAvailability::Available
        ));
    }

    #[test]
    fn jit_compiles_capture_free_lambda_callback() {
        let mut program = BytecodeProgram::new();
        let x_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("x")));
        let one_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!(1)));

        let lambda = crate::lang::bytecode::LambdaInfo::from(crate::lang::bytecode::LambdaParts {
            moves: Vec::new(),
            parameters: vec!["x".to_string()],
            instructions: vec![
                Instruction::LoadVar {
                    dest: 0,
                    var_name: x_name,
                },
                Instruction::LoadConst {
                    dest: 1,
                    constant: one_const,
                },
                Instruction::Add {
                    dest: 2,
                    left: 0,
                    right: 1,
                },
                Instruction::Return { value: 2 },
            ],
            register_count: 3,
            capture_vars: vec![],
            closure_env: AHashMap::new(),
            defining_namespace: "::test".to_string(),
            is_lazy_param: false,
            structural_hash_cache: Default::default(),
            defining_frame: None,
            result_params: Vec::new(),
            overloads: None,
        });

        let conf = val!({"jit": {"mode": "enabled", "threshold": 1}});
        let mut jit = JitRuntimeState::new(program.functions.len(), &conf);
        let result = jit
            .try_call_compiled_lambda(&program, &lambda, &[val!(41)], &[], CallNames::default())
            .unwrap();

        assert_eq!(result, Some(val!(42)));
    }

    #[test]
    fn jit_compiles_lambda_callback_with_captures() {
        let mut program = BytecodeProgram::new();
        let offset_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("offset")));
        let x_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("x")));

        let mut closure_env = AHashMap::new();
        closure_env.insert("offset".to_string(), val!(10));

        let lambda = crate::lang::bytecode::LambdaInfo::from(crate::lang::bytecode::LambdaParts {
            moves: Vec::new(),
            parameters: vec!["x".to_string()],
            instructions: vec![
                Instruction::LoadVar {
                    dest: 0,
                    var_name: offset_name,
                },
                Instruction::LoadVar {
                    dest: 1,
                    var_name: x_name,
                },
                Instruction::Add {
                    dest: 2,
                    left: 0,
                    right: 1,
                },
                Instruction::Return { value: 2 },
            ],
            register_count: 3,
            capture_vars: vec!["offset".to_string()],
            closure_env,
            defining_namespace: "::test".to_string(),
            is_lazy_param: false,
            structural_hash_cache: Default::default(),
            defining_frame: None,
            result_params: Vec::new(),
            overloads: None,
        });

        let conf = val!({"jit": {"mode": "enabled", "threshold": 1}});
        let mut jit = JitRuntimeState::new(program.functions.len(), &conf);
        let result = jit
            .try_call_compiled_lambda(
                &program,
                &lambda,
                &[val!(5)],
                &[val!(10)],
                CallNames::default(),
            )
            .unwrap();

        assert_eq!(result, Some(val!(15)));
    }

    #[test]
    fn jit_compiles_lambda_callback_with_captured_core_function_ref() {
        let mut program = BytecodeProgram::new();
        let add_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("add")));
        let x_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("x")));
        let one_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!(1)));

        let add_ref =
            crate::lang::runtime::function_ref::function_ref("::hot::math/add".to_string());
        let mut closure_env = AHashMap::new();
        closure_env.insert("add".to_string(), add_ref.clone());

        let lambda = crate::lang::bytecode::LambdaInfo::from(crate::lang::bytecode::LambdaParts {
            moves: Vec::new(),
            parameters: vec!["x".to_string()],
            instructions: vec![
                Instruction::LoadVar {
                    dest: 0,
                    var_name: add_name,
                },
                Instruction::LoadVar {
                    dest: 1,
                    var_name: x_name,
                },
                Instruction::LoadConst {
                    dest: 2,
                    constant: one_const,
                },
                Instruction::CallLambda {
                    dest: 3,
                    lambda: 0,
                    args_start: 1,
                    args_count: 2,
                },
                Instruction::Return { value: 3 },
            ],
            register_count: 4,
            capture_vars: vec!["add".to_string()],
            closure_env,
            defining_namespace: "::test".to_string(),
            is_lazy_param: false,
            structural_hash_cache: Default::default(),
            defining_frame: None,
            result_params: Vec::new(),
            overloads: None,
        });

        let conf = val!({"jit": {"mode": "enabled", "threshold": 1}});
        let mut jit = JitRuntimeState::new(program.functions.len(), &conf);
        let result = jit
            .try_call_compiled_lambda(
                &program,
                &lambda,
                &[val!(41)],
                &[add_ref],
                CallNames::default(),
            )
            .unwrap();

        assert_eq!(result, Some(val!(42)));
    }

    #[test]
    fn jit_does_not_compile_lazy_param_lambda_callback() {
        let program = BytecodeProgram::new();
        let lambda = crate::lang::bytecode::LambdaInfo::from(crate::lang::bytecode::LambdaParts {
            parameters: vec![],
            instructions: vec![Instruction::Return { value: 0 }],
            register_count: 1,
            moves: Vec::new(),
            capture_vars: vec![],
            closure_env: AHashMap::new(),
            defining_namespace: "::test".to_string(),
            is_lazy_param: true,
            structural_hash_cache: Default::default(),
            defining_frame: None,
            result_params: Vec::new(),
            overloads: None,
        });

        let conf = val!({"jit": {"mode": "enabled", "threshold": 1}});
        let mut jit = JitRuntimeState::new(program.functions.len(), &conf);
        let result = jit
            .try_call_compiled_lambda(&program, &lambda, &[], &[], CallNames::default())
            .unwrap();

        assert_eq!(result, None);
    }

    #[test]
    fn jit_compiles_and_executes_simple_int_function() {
        let mut program = BytecodeProgram::new();
        let one_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!(1)));
        let x_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("x")));

        let function = FunctionInfo {
            moves: Vec::new(),
            name: "::test/add_one".to_string(),
            namespace: "::test".to_string(),
            arity: 1,
            is_variadic: false,
            param_names: vec!["x".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false],
            flow_type: None,
            instructions: vec![
                Instruction::LoadVar {
                    dest: 0,
                    var_name: x_name,
                },
                Instruction::LoadConst {
                    dest: 1,
                    constant: one_const,
                },
                Instruction::Add {
                    dest: 2,
                    left: 0,
                    right: 1,
                },
                Instruction::Return { value: 2 },
            ],
            register_count: 3,
            source: None,
        };

        let sig = TypeSig::from_args(&[val!(41)]);
        let compiled =
            compile_supported_function(&program, 0, &function, &sig, CallNames::default()).unwrap();
        assert!(
            !compiled.needs_vm_scope(),
            "Cancellation polling must not force a lexical frame for scalar code"
        );
        let result = compiled.call(&[val!(41)]).unwrap();
        assert_eq!(result, val!(42));
    }

    #[test]
    fn jit_runtime_state_records_and_compiles() {
        let mut program = BytecodeProgram::new();
        let one_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!(1)));
        let x_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("x")));
        program.functions.push(FunctionInfo {
            moves: Vec::new(),
            name: "::test/add_one".to_string(),
            namespace: "::test".to_string(),
            arity: 1,
            is_variadic: false,
            param_names: vec!["x".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false],
            flow_type: None,
            instructions: vec![
                Instruction::LoadVar {
                    dest: 0,
                    var_name: x_name,
                },
                Instruction::LoadConst {
                    dest: 1,
                    constant: one_const,
                },
                Instruction::Add {
                    dest: 2,
                    left: 0,
                    right: 1,
                },
                Instruction::Return { value: 2 },
            ],
            register_count: 3,
            source: None,
        });

        let conf = val!({"jit": {"mode": "enabled", "threshold": 1}});
        let mut jit = JitRuntimeState::new(program.functions.len(), &conf);
        let args = [val!(10)];
        jit.record_call(0, 1, &args);
        assert!(jit.should_compile_now(0, &args));
        jit.compile_function(
            &program,
            0,
            &program.functions[0],
            &args,
            CallNames::default(),
        )
        .unwrap();
        let result = jit.try_call_compiled(0, &args).unwrap().unwrap();
        assert_eq!(result, val!(11));
    }

    #[test]
    fn jit_compiles_and_executes_simple_dec_function() {
        let mut program = BytecodeProgram::new();
        let delta_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(Val::Dec(
            D256::from_str("1.5", Context::default()).unwrap(),
        )));
        let x_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("x")));

        let function = FunctionInfo {
            moves: Vec::new(),
            name: "::test/add_dec".to_string(),
            namespace: "::test".to_string(),
            arity: 1,
            is_variadic: false,
            param_names: vec!["x".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false],
            flow_type: None,
            instructions: vec![
                Instruction::LoadVar {
                    dest: 0,
                    var_name: x_name,
                },
                Instruction::LoadConst {
                    dest: 1,
                    constant: delta_const,
                },
                Instruction::Add {
                    dest: 2,
                    left: 0,
                    right: 1,
                },
                Instruction::Return { value: 2 },
            ],
            register_count: 3,
            source: None,
        };

        let input = Val::Dec(D256::from_str("2.5", Context::default()).unwrap());
        let expected = Val::Dec(D256::from_str("4.0", Context::default()).unwrap());
        let sig = TypeSig::from_args(std::slice::from_ref(&input));
        let compiled =
            compile_supported_function(&program, 0, &function, &sig, CallNames::default()).unwrap();
        let result = compiled.call(std::slice::from_ref(&input)).unwrap();
        assert_eq!(result, expected);
    }

    #[test]
    fn jitted_cond_flow_executes_first_matching_branch() {
        let mut program = BytecodeProgram::new();
        let null_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(Val::Null));
        let one_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!(1)));
        let ten_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!(10)));
        let zero_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!(0)));
        let two_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!(2)));
        let true_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!(true)));
        let fallback_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!(1)));
        let n_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("n")));
        let b0 = program.constants.len() as u32;
        program.constants.push(Constant::StringRef("b0".into()));
        let b1 = program.constants.len() as u32;
        program.constants.push(Constant::StringRef("b1".into()));
        let default_branch = program.constants.len() as u32;
        program
            .constants
            .push(Constant::StringRef("cond_default".into()));

        program.functions.push(FunctionInfo {
            moves: Vec::new(),
            name: "::test/classify".to_string(),
            namespace: "::test".to_string(),
            arity: 1,
            is_variadic: false,
            param_names: vec!["n".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false],
            flow_type: None,
            instructions: vec![
                Instruction::BeginFlow {
                    flow_type: FlowType::Cond,
                    result_modifier: FlowResultModifier::One,
                    source: None,
                    origin_name: None,
                },
                Instruction::LoadConst {
                    dest: 0,
                    constant: null_const,
                },
                Instruction::LoadVar {
                    dest: 1,
                    var_name: n_name,
                },
                Instruction::LoadConst {
                    dest: 2,
                    constant: one_const,
                },
                Instruction::Lt {
                    dest: 3,
                    left: 1,
                    right: 2,
                },
                Instruction::CondBranchStart {
                    branch_name: b0,
                    condition: 3,
                    skip_target: 0,
                },
                Instruction::EnterScope {
                    scope_type: crate::lang::bytecode::ScopeType::Flow,
                },
                Instruction::LoadConst {
                    dest: 4,
                    constant: zero_const,
                },
                Instruction::ExitScope,
                Instruction::CondBranchEnd {
                    branch_name: b0,
                    result: 4,
                },
                Instruction::LoadVar {
                    dest: 5,
                    var_name: n_name,
                },
                Instruction::LoadConst {
                    dest: 6,
                    constant: ten_const,
                },
                Instruction::Gt {
                    dest: 7,
                    left: 5,
                    right: 6,
                },
                Instruction::CondBranchStart {
                    branch_name: b1,
                    condition: 7,
                    skip_target: 0,
                },
                Instruction::EnterScope {
                    scope_type: crate::lang::bytecode::ScopeType::Flow,
                },
                Instruction::LoadConst {
                    dest: 8,
                    constant: two_const,
                },
                Instruction::ExitScope,
                Instruction::CondBranchEnd {
                    branch_name: b1,
                    result: 8,
                },
                Instruction::LoadConst {
                    dest: 9,
                    constant: true_const,
                },
                Instruction::CondBranchStart {
                    branch_name: default_branch,
                    condition: 9,
                    skip_target: 0,
                },
                Instruction::EnterScope {
                    scope_type: crate::lang::bytecode::ScopeType::Flow,
                },
                Instruction::LoadConst {
                    dest: 10,
                    constant: fallback_const,
                },
                Instruction::ExitScope,
                Instruction::CondBranchEnd {
                    branch_name: default_branch,
                    result: 10,
                },
                Instruction::EndFlow { dest: 0 },
                Instruction::Return { value: 0 },
            ],
            register_count: 11,
            source: None,
        });

        let conf = val!({"jit": {"mode": "enabled", "threshold": 1}});
        let mut vm = make_test_vm(program, conf);

        assert_eq!(
            vm.execute_compiled_user_function(0, &[val!(-1)]).unwrap(),
            val!(0)
        );
        assert_eq!(
            vm.execute_compiled_user_function(0, &[val!(5)]).unwrap(),
            val!(1)
        );
        assert_eq!(
            vm.execute_compiled_user_function(0, &[val!(11)]).unwrap(),
            val!(2)
        );
        assert!(vm.jit_has_compiled_function(0));
    }

    /// PoC: a cond flow whose first branch produces a raw Int and whose later
    /// branch produces a Str (OwnedVal). The CondBranchEnd merge must promote
    /// every branch to a uniform `OwnedVal` so the earlier branch's raw Int is
    /// not later reinterpreted as an `Arc<Val>` pointer on the EndFlow/Return
    /// path (which previously caused a SIGSEGV).
    #[test]
    fn jitted_cond_flow_mixed_branch_kinds_memory_safety() {
        let mut program = BytecodeProgram::new();
        let null_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(Val::Null));
        let one_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!(1)));
        let int_result_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!(7)));
        let str_result_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("hello")));
        let true_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!(true)));
        let n_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("n")));
        let b0 = program.constants.len() as u32;
        program.constants.push(Constant::StringRef("b0".into()));
        let default_branch = program.constants.len() as u32;
        program
            .constants
            .push(Constant::StringRef("cond_default".into()));

        program.functions.push(FunctionInfo {
            moves: Vec::new(),
            name: "::test/mixed".to_string(),
            namespace: "::test".to_string(),
            arity: 1,
            is_variadic: false,
            param_names: vec!["n".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false],
            flow_type: None,
            instructions: vec![
                Instruction::BeginFlow {
                    flow_type: FlowType::Cond,
                    result_modifier: FlowResultModifier::One,
                    source: None,
                    origin_name: None,
                },
                Instruction::LoadConst {
                    dest: 0,
                    constant: null_const,
                },
                Instruction::LoadVar {
                    dest: 1,
                    var_name: n_name,
                },
                Instruction::LoadConst {
                    dest: 2,
                    constant: one_const,
                },
                Instruction::Lt {
                    dest: 3,
                    left: 1,
                    right: 2,
                },
                Instruction::CondBranchStart {
                    branch_name: b0,
                    condition: 3,
                    skip_target: 0,
                },
                Instruction::EnterScope {
                    scope_type: crate::lang::bytecode::ScopeType::Flow,
                },
                Instruction::LoadConst {
                    dest: 4,
                    constant: int_result_const,
                },
                Instruction::ExitScope,
                Instruction::CondBranchEnd {
                    branch_name: b0,
                    result: 4,
                },
                Instruction::LoadConst {
                    dest: 5,
                    constant: true_const,
                },
                Instruction::CondBranchStart {
                    branch_name: default_branch,
                    condition: 5,
                    skip_target: 0,
                },
                Instruction::EnterScope {
                    scope_type: crate::lang::bytecode::ScopeType::Flow,
                },
                Instruction::LoadConst {
                    dest: 6,
                    constant: str_result_const,
                },
                Instruction::ExitScope,
                Instruction::CondBranchEnd {
                    branch_name: default_branch,
                    result: 6,
                },
                Instruction::EndFlow { dest: 0 },
                Instruction::Return { value: 0 },
            ],
            register_count: 7,
            source: None,
        });

        let conf = val!({"jit": {"mode": "enabled", "threshold": 1}});
        let mut vm = make_test_vm(program, conf);

        // Warm up + compile with the Str branch (n >= 1).
        assert_eq!(
            vm.execute_compiled_user_function(0, &[val!(5)]).unwrap(),
            val!("hello")
        );
        assert!(vm.jit_has_compiled_function(0));
        // Now take the Int branch through the compiled code.
        assert_eq!(
            vm.execute_compiled_user_function(0, &[val!(-1)]).unwrap(),
            val!(7)
        );
    }

    #[test]
    fn jitted_cond_flow_skips_unselected_branch_work() {
        let mut program = BytecodeProgram::new();
        let null_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(Val::Null));
        let false_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!(false)));
        let true_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!(true)));
        let one_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!(1)));
        let zero_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!(0)));
        let ok_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!(42)));
        let skipped_branch = program.constants.len() as u32;
        program
            .constants
            .push(Constant::StringRef("skipped".into()));
        let selected_branch = program.constants.len() as u32;
        program
            .constants
            .push(Constant::StringRef("selected".into()));

        program.functions.push(FunctionInfo {
            name: "::hot::math/div".to_string(),
            namespace: "::hot::math".to_string(),
            arity: 2,
            is_variadic: false,
            param_names: vec!["a".to_string(), "b".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false, false],
            flow_type: None,
            instructions: vec![],
            register_count: 0,
            moves: Vec::new(),
            source: None,
        });

        program.functions.push(FunctionInfo {
            moves: Vec::new(),
            name: "::test/skips_branch".to_string(),
            namespace: "::test".to_string(),
            arity: 0,
            is_variadic: false,
            param_names: vec![],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![],
            flow_type: None,
            instructions: vec![
                Instruction::BeginFlow {
                    flow_type: FlowType::Cond,
                    result_modifier: FlowResultModifier::One,
                    source: None,
                    origin_name: None,
                },
                Instruction::LoadConst {
                    dest: 0,
                    constant: null_const,
                },
                Instruction::LoadConst {
                    dest: 1,
                    constant: false_const,
                },
                Instruction::CondBranchStart {
                    branch_name: skipped_branch,
                    condition: 1,
                    skip_target: 0,
                },
                Instruction::EnterScope {
                    scope_type: crate::lang::bytecode::ScopeType::Flow,
                },
                Instruction::LoadConst {
                    dest: 2,
                    constant: one_const,
                },
                Instruction::LoadConst {
                    dest: 3,
                    constant: zero_const,
                },
                Instruction::CallUserFunction {
                    dest: 4,
                    function_id: 0,
                    args_start: 2,
                    args_count: 2,
                },
                Instruction::ExitScope,
                Instruction::CondBranchEnd {
                    branch_name: skipped_branch,
                    result: 4,
                },
                Instruction::LoadConst {
                    dest: 5,
                    constant: true_const,
                },
                Instruction::CondBranchStart {
                    branch_name: selected_branch,
                    condition: 5,
                    skip_target: 0,
                },
                Instruction::EnterScope {
                    scope_type: crate::lang::bytecode::ScopeType::Flow,
                },
                Instruction::LoadConst {
                    dest: 6,
                    constant: ok_const,
                },
                Instruction::ExitScope,
                Instruction::CondBranchEnd {
                    branch_name: selected_branch,
                    result: 6,
                },
                Instruction::EndFlow { dest: 0 },
                Instruction::Return { value: 0 },
            ],
            register_count: 7,
            source: None,
        });

        let conf = val!({"jit": {"mode": "enabled", "threshold": 1}});
        let mut vm = make_test_vm(program, conf);

        assert_eq!(vm.execute_compiled_user_function(1, &[]).unwrap(), val!(42));
        assert!(vm.jit_has_compiled_function(1));
    }

    #[test]
    fn jitted_match_flow_executes_value_literal_arm() {
        let mut program = BytecodeProgram::new();
        let null_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(Val::Null));
        let x_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("x")));
        let one_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!(1)));
        let two_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!(2)));
        let ten_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!(10)));
        let fallback_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!(0)));
        let arm_one = program.constants.len() as u32;
        program.constants.push(Constant::StringRef("one".into()));
        let arm_two = program.constants.len() as u32;
        program.constants.push(Constant::StringRef("two".into()));
        let default_branch = program.constants.len() as u32;
        program.constants.push(Constant::StringRef("_".into()));

        program.functions.push(FunctionInfo {
            moves: Vec::new(),
            name: "::test/match_value".to_string(),
            namespace: "::test".to_string(),
            arity: 1,
            is_variadic: false,
            param_names: vec!["x".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false],
            flow_type: None,
            instructions: vec![
                Instruction::BeginFlow {
                    flow_type: FlowType::Match,
                    result_modifier: FlowResultModifier::One,
                    source: None,
                    origin_name: None,
                },
                Instruction::LoadConst {
                    dest: 0,
                    constant: null_const,
                },
                Instruction::LoadVar {
                    dest: 1,
                    var_name: x_name,
                },
                Instruction::GetTypePath { dest: 2, value: 1 },
                Instruction::LoadConst {
                    dest: 3,
                    constant: one_const,
                },
                Instruction::Eq {
                    dest: 4,
                    left: 1,
                    right: 3,
                },
                Instruction::CondBranchStart {
                    branch_name: arm_one,
                    condition: 4,
                    skip_target: 0,
                },
                Instruction::EnterScope {
                    scope_type: crate::lang::bytecode::ScopeType::Flow,
                },
                Instruction::LoadConst {
                    dest: 5,
                    constant: ten_const,
                },
                Instruction::ExitScope,
                Instruction::CondBranchEnd {
                    branch_name: arm_one,
                    result: 5,
                },
                Instruction::LoadConst {
                    dest: 6,
                    constant: two_const,
                },
                Instruction::Eq {
                    dest: 7,
                    left: 1,
                    right: 6,
                },
                Instruction::CondBranchStart {
                    branch_name: arm_two,
                    condition: 7,
                    skip_target: 0,
                },
                Instruction::EnterScope {
                    scope_type: crate::lang::bytecode::ScopeType::Flow,
                },
                Instruction::LoadConst {
                    dest: 8,
                    constant: two_const,
                },
                Instruction::ExitScope,
                Instruction::CondBranchEnd {
                    branch_name: arm_two,
                    result: 8,
                },
                Instruction::LoadConst {
                    dest: 9,
                    constant: one_const,
                },
                Instruction::CondBranchStart {
                    branch_name: default_branch,
                    condition: 9,
                    skip_target: 0,
                },
                Instruction::EnterScope {
                    scope_type: crate::lang::bytecode::ScopeType::Flow,
                },
                Instruction::LoadConst {
                    dest: 10,
                    constant: fallback_const,
                },
                Instruction::ExitScope,
                Instruction::CondBranchEnd {
                    branch_name: default_branch,
                    result: 10,
                },
                Instruction::EndFlow { dest: 0 },
                Instruction::Return { value: 0 },
            ],
            register_count: 11,
            source: None,
        });

        let conf = val!({"jit": {"mode": "enabled", "threshold": 1}});
        let mut vm = make_test_vm(program, conf);

        assert_eq!(
            vm.execute_compiled_user_function(0, &[val!(1)]).unwrap(),
            val!(10)
        );
        assert_eq!(
            vm.execute_compiled_user_function(0, &[val!(2)]).unwrap(),
            val!(2)
        );
        assert_eq!(
            vm.execute_compiled_user_function(0, &[val!(7)]).unwrap(),
            val!(0)
        );
        assert!(vm.jit_has_compiled_function(0));
    }

    #[test]
    fn jitted_match_flow_executes_primitive_type_arm() {
        let mut program = BytecodeProgram::new();
        let null_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(Val::Null));
        let x_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("x")));
        let int_type_const = program.constants.len() as u32;
        program
            .constants
            .push(Constant::Val(val!("::hot::type/Int")));
        let true_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!(true)));
        let one_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!(1)));
        let zero_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!(0)));
        let int_arm = program.constants.len() as u32;
        program.constants.push(Constant::StringRef("Int".into()));
        let default_branch = program.constants.len() as u32;
        program.constants.push(Constant::StringRef("_".into()));

        program.functions.push(FunctionInfo {
            moves: Vec::new(),
            name: "::test/match_type".to_string(),
            namespace: "::test".to_string(),
            arity: 1,
            is_variadic: false,
            param_names: vec!["x".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false],
            flow_type: None,
            instructions: vec![
                Instruction::BeginFlow {
                    flow_type: FlowType::Match,
                    result_modifier: FlowResultModifier::One,
                    source: None,
                    origin_name: None,
                },
                Instruction::LoadConst {
                    dest: 0,
                    constant: null_const,
                },
                Instruction::LoadVar {
                    dest: 1,
                    var_name: x_name,
                },
                Instruction::GetTypePath { dest: 2, value: 1 },
                Instruction::LoadConst {
                    dest: 3,
                    constant: int_type_const,
                },
                Instruction::IsType {
                    dest: 4,
                    value: 1,
                    type_path: 3,
                },
                Instruction::CondBranchStart {
                    branch_name: int_arm,
                    condition: 4,
                    skip_target: 0,
                },
                Instruction::EnterScope {
                    scope_type: crate::lang::bytecode::ScopeType::Flow,
                },
                Instruction::LoadConst {
                    dest: 5,
                    constant: one_const,
                },
                Instruction::ExitScope,
                Instruction::CondBranchEnd {
                    branch_name: int_arm,
                    result: 5,
                },
                Instruction::LoadConst {
                    dest: 6,
                    constant: true_const,
                },
                Instruction::CondBranchStart {
                    branch_name: default_branch,
                    condition: 6,
                    skip_target: 0,
                },
                Instruction::EnterScope {
                    scope_type: crate::lang::bytecode::ScopeType::Flow,
                },
                Instruction::LoadConst {
                    dest: 7,
                    constant: zero_const,
                },
                Instruction::ExitScope,
                Instruction::CondBranchEnd {
                    branch_name: default_branch,
                    result: 7,
                },
                Instruction::EndFlow { dest: 0 },
                Instruction::Return { value: 0 },
            ],
            register_count: 8,
            source: None,
        });

        let conf = val!({"jit": {"mode": "enabled", "threshold": 1}});
        let mut vm = make_test_vm(program, conf);

        assert_eq!(
            vm.execute_compiled_user_function(0, &[val!(9)]).unwrap(),
            val!(1)
        );
        assert!(vm.jit_has_compiled_function(0));
    }

    #[test]
    fn jitted_cond_all_flow_returns_last_matching_result_for_one_modifier() {
        let mut program = BytecodeProgram::new();
        let null_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(Val::Null));
        let true_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!(true)));
        let one_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!(1)));
        let two_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!(2)));
        let three_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!(3)));
        let b0 = program.constants.len() as u32;
        program.constants.push(Constant::StringRef("b0".into()));
        let b1 = program.constants.len() as u32;
        program.constants.push(Constant::StringRef("b1".into()));
        let default_branch = program.constants.len() as u32;
        program
            .constants
            .push(Constant::StringRef("cond_default".into()));

        program.functions.push(FunctionInfo {
            moves: Vec::new(),
            name: "::test/cond_all".to_string(),
            namespace: "::test".to_string(),
            arity: 0,
            is_variadic: false,
            param_names: vec![],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![],
            flow_type: None,
            instructions: vec![
                Instruction::BeginFlow {
                    flow_type: FlowType::CondAll,
                    result_modifier: FlowResultModifier::One,
                    source: None,
                    origin_name: None,
                },
                Instruction::LoadConst {
                    dest: 0,
                    constant: null_const,
                },
                Instruction::LoadConst {
                    dest: 1,
                    constant: true_const,
                },
                Instruction::CondBranchStart {
                    branch_name: b0,
                    condition: 1,
                    skip_target: 0,
                },
                Instruction::EnterScope {
                    scope_type: crate::lang::bytecode::ScopeType::Flow,
                },
                Instruction::LoadConst {
                    dest: 2,
                    constant: one_const,
                },
                Instruction::ExitScope,
                Instruction::CondBranchEnd {
                    branch_name: b0,
                    result: 2,
                },
                Instruction::LoadConst {
                    dest: 3,
                    constant: true_const,
                },
                Instruction::CondBranchStart {
                    branch_name: b1,
                    condition: 3,
                    skip_target: 0,
                },
                Instruction::EnterScope {
                    scope_type: crate::lang::bytecode::ScopeType::Flow,
                },
                Instruction::LoadConst {
                    dest: 4,
                    constant: two_const,
                },
                Instruction::ExitScope,
                Instruction::CondBranchEnd {
                    branch_name: b1,
                    result: 4,
                },
                Instruction::LoadConst {
                    dest: 5,
                    constant: true_const,
                },
                Instruction::CondBranchStart {
                    branch_name: default_branch,
                    condition: 5,
                    skip_target: 0,
                },
                Instruction::EnterScope {
                    scope_type: crate::lang::bytecode::ScopeType::Flow,
                },
                Instruction::LoadConst {
                    dest: 6,
                    constant: three_const,
                },
                Instruction::ExitScope,
                Instruction::CondBranchEnd {
                    branch_name: default_branch,
                    result: 6,
                },
                Instruction::EndFlow { dest: 0 },
                Instruction::Return { value: 0 },
            ],
            register_count: 7,
            source: None,
        });

        let conf = val!({"jit": {"mode": "enabled", "threshold": 1}});
        let mut vm = make_test_vm(program, conf);

        assert_eq!(vm.execute_compiled_user_function(0, &[]).unwrap(), val!(3));
        assert!(vm.jit_has_compiled_function(0));
    }

    #[test]
    fn jitted_match_all_flow_returns_last_matching_result_for_one_modifier() {
        let mut program = BytecodeProgram::new();
        let null_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(Val::Null));
        let x_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("x")));
        let one_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!(1)));
        let int_type_const = program.constants.len() as u32;
        program
            .constants
            .push(Constant::Val(val!("::hot::type/Int")));
        let true_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!(true)));
        let ten_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!(10)));
        let twenty_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!(20)));
        let thirty_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!(30)));
        let arm_one = program.constants.len() as u32;
        program.constants.push(Constant::StringRef("one".into()));
        let arm_int = program.constants.len() as u32;
        program.constants.push(Constant::StringRef("Int".into()));
        let default_branch = program.constants.len() as u32;
        program.constants.push(Constant::StringRef("_".into()));

        program.functions.push(FunctionInfo {
            moves: Vec::new(),
            name: "::test/match_all".to_string(),
            namespace: "::test".to_string(),
            arity: 1,
            is_variadic: false,
            param_names: vec!["x".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false],
            flow_type: None,
            instructions: vec![
                Instruction::BeginFlow {
                    flow_type: FlowType::MatchAll,
                    result_modifier: FlowResultModifier::One,
                    source: None,
                    origin_name: None,
                },
                Instruction::LoadConst {
                    dest: 0,
                    constant: null_const,
                },
                Instruction::LoadVar {
                    dest: 1,
                    var_name: x_name,
                },
                Instruction::GetTypePath { dest: 2, value: 1 },
                Instruction::LoadConst {
                    dest: 3,
                    constant: one_const,
                },
                Instruction::Eq {
                    dest: 4,
                    left: 1,
                    right: 3,
                },
                Instruction::CondBranchStart {
                    branch_name: arm_one,
                    condition: 4,
                    skip_target: 0,
                },
                Instruction::EnterScope {
                    scope_type: crate::lang::bytecode::ScopeType::Flow,
                },
                Instruction::LoadConst {
                    dest: 5,
                    constant: ten_const,
                },
                Instruction::ExitScope,
                Instruction::CondBranchEnd {
                    branch_name: arm_one,
                    result: 5,
                },
                Instruction::LoadConst {
                    dest: 6,
                    constant: int_type_const,
                },
                Instruction::IsType {
                    dest: 7,
                    value: 1,
                    type_path: 6,
                },
                Instruction::CondBranchStart {
                    branch_name: arm_int,
                    condition: 7,
                    skip_target: 0,
                },
                Instruction::EnterScope {
                    scope_type: crate::lang::bytecode::ScopeType::Flow,
                },
                Instruction::LoadConst {
                    dest: 8,
                    constant: twenty_const,
                },
                Instruction::ExitScope,
                Instruction::CondBranchEnd {
                    branch_name: arm_int,
                    result: 8,
                },
                Instruction::LoadConst {
                    dest: 9,
                    constant: true_const,
                },
                Instruction::CondBranchStart {
                    branch_name: default_branch,
                    condition: 9,
                    skip_target: 0,
                },
                Instruction::EnterScope {
                    scope_type: crate::lang::bytecode::ScopeType::Flow,
                },
                Instruction::LoadConst {
                    dest: 10,
                    constant: thirty_const,
                },
                Instruction::ExitScope,
                Instruction::CondBranchEnd {
                    branch_name: default_branch,
                    result: 10,
                },
                Instruction::EndFlow { dest: 0 },
                Instruction::Return { value: 0 },
            ],
            register_count: 11,
            source: None,
        });

        let conf = val!({"jit": {"mode": "enabled", "threshold": 1}});
        let mut vm = make_test_vm(program, conf);

        assert_eq!(
            vm.execute_compiled_user_function(0, &[val!(1)]).unwrap(),
            val!(30)
        );
        assert!(vm.jit_has_compiled_function(0));
    }

    // (Aggregate flow modifier tests removed)

    #[test]
    fn jitted_function_roundtrips_owned_vec_param() {
        let mut program = BytecodeProgram::new();
        let x_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("x")));

        program.functions.push(FunctionInfo {
            moves: Vec::new(),
            name: "::test/echo_vec".to_string(),
            namespace: "::test".to_string(),
            arity: 1,
            is_variadic: false,
            param_names: vec!["x".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false],
            flow_type: None,
            instructions: vec![
                Instruction::LoadVar {
                    dest: 0,
                    var_name: x_name,
                },
                Instruction::Return { value: 0 },
            ],
            register_count: 1,
            source: None,
        });

        let conf = val!({"jit": {"mode": "enabled", "threshold": 1}});
        let mut vm = make_test_vm(program, conf);
        let input = Val::vec(vec![val!(1), val!(2), val!(3)]);

        assert_eq!(
            vm.execute_compiled_user_function(0, std::slice::from_ref(&input))
                .unwrap(),
            input
        );
        assert!(vm.jit_has_compiled_function(0));
    }

    #[test]
    fn jitted_function_compares_owned_vec_args_for_equality() {
        let mut program = BytecodeProgram::new();
        let left_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("left")));
        let right_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("right")));

        program.functions.push(FunctionInfo {
            moves: Vec::new(),
            name: "::test/vec_eq".to_string(),
            namespace: "::test".to_string(),
            arity: 2,
            is_variadic: false,
            param_names: vec!["left".to_string(), "right".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false, false],
            flow_type: None,
            instructions: vec![
                Instruction::LoadVar {
                    dest: 0,
                    var_name: left_name,
                },
                Instruction::LoadVar {
                    dest: 1,
                    var_name: right_name,
                },
                Instruction::Eq {
                    dest: 2,
                    left: 0,
                    right: 1,
                },
                Instruction::Return { value: 2 },
            ],
            register_count: 3,
            source: None,
        });

        let conf = val!({"jit": {"mode": "enabled", "threshold": 1}});
        let mut vm = make_test_vm(program, conf);

        assert_eq!(
            vm.execute_compiled_user_function(
                0,
                &[
                    Val::vec(vec![val!(1), val!(2)]),
                    Val::vec(vec![val!(1), val!(2)])
                ]
            )
            .unwrap(),
            val!(true)
        );
        assert_eq!(
            vm.execute_compiled_user_function(
                0,
                &[
                    Val::vec(vec![val!(1), val!(2)]),
                    Val::vec(vec![val!(1), val!(3)])
                ]
            )
            .unwrap(),
            val!(false)
        );
        assert!(vm.jit_has_compiled_function(0));
    }

    #[test]
    fn jitted_function_uses_owned_value_truthiness() {
        let mut program = BytecodeProgram::new();
        let value_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("value")));
        let one_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!(1)));
        let zero_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!(0)));

        program.functions.push(FunctionInfo {
            moves: Vec::new(),
            name: "::test/owned_truthy".to_string(),
            namespace: "::test".to_string(),
            arity: 1,
            is_variadic: false,
            param_names: vec!["value".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false],
            flow_type: None,
            instructions: vec![
                Instruction::LoadVar {
                    dest: 0,
                    var_name: value_name,
                },
                Instruction::JumpIf {
                    condition: 0,
                    offset: 4,
                },
                Instruction::LoadConst {
                    dest: 1,
                    constant: zero_const,
                },
                Instruction::Return { value: 1 },
                Instruction::LoadConst {
                    dest: 2,
                    constant: one_const,
                },
                Instruction::Return { value: 2 },
            ],
            register_count: 3,
            source: None,
        });

        let conf = val!({"jit": {"mode": "enabled", "threshold": 1}});
        let mut vm = make_test_vm(program, conf);

        assert_eq!(
            vm.execute_compiled_user_function(0, &[Val::vec(vec![])])
                .unwrap(),
            val!(1)
        );
        assert!(vm.jit_has_compiled_function(0));
    }

    fn make_test_vm(program: BytecodeProgram, conf: crate::val::Val) -> VirtualMachine {
        VirtualMachine::new(
            Arc::new(program),
            None,
            Arc::new(IndexMap::<String, FunctionId>::new()),
            Arc::new(IndexMap::<String, FunctionId>::new()),
            Arc::new(IndexMap::<(String, String), String>::new()),
            Arc::new(CoreVariableRegistry::new()),
            Some(conf),
        )
    }

    fn dynamic_dot_set_program() -> BytecodeProgram {
        let mut program = BytecodeProgram::new();
        let object_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("object")));
        let key_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("key")));
        let value_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("value")));
        program.functions.push(FunctionInfo {
            moves: Vec::new(),
            name: "::test/dynamic-set".to_string(),
            namespace: "::test".to_string(),
            arity: 3,
            is_variadic: false,
            param_names: vec!["object".to_string(), "key".to_string(), "value".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false, false, false],
            flow_type: None,
            instructions: vec![
                Instruction::LoadVar {
                    dest: 0,
                    var_name: object_name,
                },
                Instruction::LoadVar {
                    dest: 1,
                    var_name: key_name,
                },
                Instruction::LoadVar {
                    dest: 2,
                    var_name: value_name,
                },
                Instruction::DynamicDotSet {
                    object: 0,
                    property: 1,
                    value: 2,
                    back: false,
                },
                Instruction::Return { value: 0 },
            ],
            register_count: 3,
            source: None,
        });
        program
    }

    fn static_dot_set_program(property_name: &str) -> BytecodeProgram {
        let mut program = BytecodeProgram::new();
        let object_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("object")));
        let property = program.constants.len() as u32;
        program
            .constants
            .push(Constant::Val(Val::from(property_name.to_string())));
        let value_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("value")));
        program.functions.push(FunctionInfo {
            moves: Vec::new(),
            name: "::test/static-property".to_string(),
            namespace: "::test".to_string(),
            arity: 2,
            is_variadic: false,
            param_names: vec!["object".to_string(), "value".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false, false],
            flow_type: None,
            instructions: vec![
                Instruction::LoadVar {
                    dest: 0,
                    var_name: object_name,
                },
                Instruction::LoadVar {
                    dest: 1,
                    var_name: value_name,
                },
                Instruction::DotSet {
                    object: 0,
                    property,
                    value: 1,
                    back: false,
                },
                Instruction::Return { value: 0 },
            ],
            register_count: 2,
            source: None,
        });
        program
    }

    fn constant_object_set_program(dynamic: bool) -> BytecodeProgram {
        let mut program = BytecodeProgram::new();
        let object = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!({"a": 0})));
        let property = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("a")));
        let value_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("value")));

        let mut instructions = vec![
            Instruction::LoadConst {
                dest: 0,
                constant: object,
            },
            Instruction::LoadVar {
                dest: 1,
                var_name: value_name,
            },
        ];
        if dynamic {
            instructions.push(Instruction::LoadConst {
                dest: 2,
                constant: property,
            });
            instructions.push(Instruction::DynamicDotSet {
                object: 0,
                property: 2,
                value: 1,
                back: false,
            });
        } else {
            instructions.push(Instruction::DotSet {
                object: 0,
                property,
                value: 1,
                back: false,
            });
        }
        instructions.push(Instruction::Return { value: 0 });

        program.functions.push(FunctionInfo {
            name: "::test/constant-object-set".to_string(),
            namespace: "::test".to_string(),
            arity: 1,
            is_variadic: false,
            param_names: vec!["value".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false],
            flow_type: None,
            instructions,
            register_count: if dynamic { 3 } else { 2 },
            moves: Vec::new(),
            source: None,
        });
        program
    }

    #[test]
    fn jitted_function_uses_defining_namespace_for_alias_lookup() {
        let mut program = BytecodeProgram::new();
        let ok_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("ok")));
        let alias_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("http-request")));

        program.functions.push(FunctionInfo {
            moves: Vec::new(),
            name: "::dep/target".to_string(),
            namespace: "::dep".to_string(),
            arity: 0,
            is_variadic: false,
            param_names: vec![],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![],
            flow_type: None,
            instructions: vec![
                Instruction::LoadConst {
                    dest: 0,
                    constant: ok_const,
                },
                Instruction::Return { value: 0 },
            ],
            register_count: 1,
            source: None,
        });
        program.functions.push(FunctionInfo {
            moves: Vec::new(),
            name: "::lib/call-alias".to_string(),
            namespace: "::lib".to_string(),
            arity: 0,
            is_variadic: false,
            param_names: vec![],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![],
            flow_type: None,
            instructions: vec![
                Instruction::LoadVar {
                    dest: 0,
                    var_name: alias_name,
                },
                Instruction::Call {
                    dest: 1,
                    function: 0,
                    args_start: 2,
                    args_count: 0,
                },
                Instruction::Return { value: 1 },
            ],
            register_count: 2,
            source: None,
        });

        let mut function_mapping = IndexMap::new();
        function_mapping.insert("::dep/target".to_string(), 0);
        function_mapping.insert("::dep/target/0".to_string(), 0);
        function_mapping.insert("::lib/call-alias".to_string(), 1);
        function_mapping.insert("::lib/call-alias/0".to_string(), 1);

        let make_vm = |conf| {
            let mut vm = VirtualMachine::new(
                Arc::new(program.clone()),
                None,
                Arc::new(function_mapping.clone()),
                Arc::new(IndexMap::<String, FunctionId>::new()),
                Arc::new(IndexMap::<(String, String), String>::new()),
                Arc::new(CoreVariableRegistry::new()),
                Some(conf),
            );
            vm.insert_namespace_var("::lib", "http-request".to_string(), val!("::dep/target"));
            vm.set_current_namespace("::live".to_string());
            vm
        };

        let mut interp_vm = make_vm(val!({"jit": {"mode": "disabled"}}));
        assert_eq!(
            interp_vm.execute_compiled_user_function(1, &[]).unwrap(),
            val!("ok")
        );

        let mut jit_vm = make_vm(val!({"jit": {"mode": "enabled", "threshold": 1}}));
        assert_eq!(
            jit_vm.execute_compiled_user_function(1, &[]).unwrap(),
            val!("ok")
        );
        assert!(jit_vm.jit_has_compiled_function(1));
        assert_eq!(jit_vm.get_current_namespace(), "::live");
    }

    #[test]
    fn jitted_function_preserves_param_scope_for_lazy_core_lookup() {
        let mut program = BytecodeProgram::new();
        let predicate_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("predicate")));
        let true_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(Val::Bool(true)));
        let one_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!(1)));

        program.functions.push(FunctionInfo {
            moves: Vec::new(),
            name: "::hot::coll/call-predicate".to_string(),
            namespace: "::hot::coll".to_string(),
            arity: 1,
            is_variadic: false,
            param_names: vec!["predicate".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false],
            flow_type: None,
            instructions: vec![
                Instruction::LoadConst {
                    dest: 0,
                    constant: predicate_name,
                },
                Instruction::LoadConst {
                    dest: 1,
                    constant: one_const,
                },
                Instruction::Call {
                    dest: 2,
                    function: 0,
                    args_start: 1,
                    args_count: 1,
                },
                Instruction::Return { value: 2 },
            ],
            register_count: 3,
            source: None,
        });

        let mut function_mapping = IndexMap::new();
        function_mapping.insert("::hot::coll/call-predicate".to_string(), 0);
        function_mapping.insert("::hot::coll/call-predicate/1".to_string(), 0);

        let predicate = Val::Box(Box::new(crate::lang::bytecode::LambdaInfo::from(
            crate::lang::bytecode::LambdaParts {
                parameters: vec!["x".to_string()],
                instructions: vec![
                    Instruction::LoadConst {
                        dest: 0,
                        constant: true_const,
                    },
                    Instruction::Return { value: 0 },
                ],
                register_count: 1,
                moves: Vec::new(),
                capture_vars: vec![],
                closure_env: AHashMap::new(),
                defining_namespace: "::test".to_string(),
                is_lazy_param: false,
                structural_hash_cache: Default::default(),
                defining_frame: None,
                result_params: Vec::new(),
                overloads: None,
            },
        )));

        let make_vm = |conf| {
            VirtualMachine::new(
                Arc::new(program.clone()),
                None,
                Arc::new(function_mapping.clone()),
                Arc::new(IndexMap::<String, FunctionId>::new()),
                Arc::new(IndexMap::<(String, String), String>::new()),
                Arc::new(CoreVariableRegistry::new()),
                Some(conf),
            )
        };

        let mut interp_vm = make_vm(val!({"jit": {"mode": "disabled", "threshold": 1}}));
        let interp = interp_vm
            .execute_compiled_user_function(0, std::slice::from_ref(&predicate))
            .expect("interpreter should resolve predicate from probe scope");
        assert_eq!(interp, Val::Bool(true));

        let mut jit_vm = make_vm(val!({"jit": {"mode": "enabled", "threshold": 1}}));
        let jitted = jit_vm
            .execute_compiled_user_function(0, &[predicate])
            .expect("JIT should preserve predicate parameter scope for VM callbacks");
        assert_eq!(jitted, Val::Bool(true));
        assert!(jit_vm.jit_has_compiled_function(0));
    }

    #[test]
    fn vm_executes_jitted_function_with_threshold_1() {
        let mut program = BytecodeProgram::new();
        let one_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!(1)));
        let x_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("x")));
        program.functions.push(FunctionInfo {
            moves: Vec::new(),
            name: "::test/add_one".to_string(),
            namespace: "::test".to_string(),
            arity: 1,
            is_variadic: false,
            param_names: vec!["x".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false],
            flow_type: None,
            instructions: vec![
                Instruction::LoadVar {
                    dest: 0,
                    var_name: x_name,
                },
                Instruction::LoadConst {
                    dest: 1,
                    constant: one_const,
                },
                Instruction::Add {
                    dest: 2,
                    left: 0,
                    right: 1,
                },
                Instruction::Return { value: 2 },
            ],
            register_count: 3,
            source: None,
        });

        let conf = val!({"jit": {"mode": "enabled", "threshold": 1}});
        let mut vm = make_test_vm(program, conf);
        let result = vm.execute_compiled_user_function(0, &[val!(9)]).unwrap();
        assert_eq!(result, val!(10));
        assert!(vm.jit_has_compiled_function(0));
    }

    #[test]
    fn vm_executes_jitted_branching_function() {
        let mut program = BytecodeProgram::new();
        let one_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!(1)));
        let zero_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!(0)));
        let x_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("x")));
        program.functions.push(FunctionInfo {
            moves: Vec::new(),
            name: "::test/is_positive".to_string(),
            namespace: "::test".to_string(),
            arity: 1,
            is_variadic: false,
            param_names: vec!["x".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false],
            flow_type: None,
            instructions: vec![
                Instruction::LoadVar {
                    dest: 0,
                    var_name: x_name,
                },
                Instruction::LoadConst {
                    dest: 1,
                    constant: zero_const,
                },
                Instruction::Gt {
                    dest: 2,
                    left: 0,
                    right: 1,
                },
                Instruction::JumpIfNot {
                    condition: 2,
                    offset: 6,
                },
                Instruction::LoadConst {
                    dest: 3,
                    constant: one_const,
                },
                Instruction::Return { value: 3 },
                Instruction::LoadConst {
                    dest: 4,
                    constant: zero_const,
                },
                Instruction::Return { value: 4 },
            ],
            register_count: 5,
            source: None,
        });

        let conf = val!({"jit": {"mode": "enabled", "threshold": 1}});
        let mut vm = make_test_vm(program, conf);
        let positive = vm.execute_compiled_user_function(0, &[val!(7)]).unwrap();
        let non_positive = vm.execute_compiled_user_function(0, &[val!(0)]).unwrap();
        assert_eq!(positive, val!(1));
        assert_eq!(non_positive, val!(0));
        assert!(vm.jit_has_compiled_function(0));
    }

    #[test]
    fn vm_executes_jitted_self_recursive_int_function() {
        let mut program = BytecodeProgram::new();
        let one_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!(1)));
        let zero_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!(0)));
        let n_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("n")));
        program.functions.push(FunctionInfo {
            moves: Vec::new(),
            name: "::test/sum_down".to_string(),
            namespace: "::test".to_string(),
            arity: 1,
            is_variadic: false,
            param_names: vec!["n".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false],
            flow_type: None,
            instructions: vec![
                Instruction::LoadVar {
                    dest: 0,
                    var_name: n_name,
                },
                Instruction::LoadConst {
                    dest: 1,
                    constant: one_const,
                },
                Instruction::Lt {
                    dest: 2,
                    left: 0,
                    right: 1,
                },
                Instruction::JumpIfNot {
                    condition: 2,
                    offset: 6,
                },
                Instruction::LoadConst {
                    dest: 3,
                    constant: zero_const,
                },
                Instruction::Return { value: 3 },
                Instruction::LoadVar {
                    dest: 4,
                    var_name: n_name,
                },
                Instruction::LoadVar {
                    dest: 5,
                    var_name: n_name,
                },
                Instruction::LoadConst {
                    dest: 6,
                    constant: one_const,
                },
                Instruction::Sub {
                    dest: 7,
                    left: 5,
                    right: 6,
                },
                Instruction::CallUserFunction {
                    dest: 8,
                    function_id: 0,
                    args_start: 7,
                    args_count: 1,
                },
                Instruction::Add {
                    dest: 9,
                    left: 4,
                    right: 8,
                },
                Instruction::Return { value: 9 },
            ],
            register_count: 10,
            source: None,
        });

        let conf = val!({"jit": {"mode": "enabled", "threshold": 1}});
        let mut vm = make_test_vm(program, conf);
        let result = vm.execute_compiled_user_function(0, &[val!(5)]).unwrap();
        assert_eq!(result, val!(15));
        assert!(vm.jit_has_compiled_function(0));
    }

    #[test]
    fn vm_executes_jitted_self_tail_recursive_function() {
        let mut program = BytecodeProgram::new();
        let one_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!(1)));
        let n_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("n")));
        let acc_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("acc")));
        program.functions.push(FunctionInfo {
            moves: Vec::new(),
            name: "::test/sum_tail".to_string(),
            namespace: "::test".to_string(),
            arity: 2,
            is_variadic: false,
            param_names: vec!["n".to_string(), "acc".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false, false],
            flow_type: None,
            instructions: vec![
                Instruction::LoadVar {
                    dest: 0,
                    var_name: n_name,
                },
                Instruction::LoadConst {
                    dest: 1,
                    constant: one_const,
                },
                Instruction::Lt {
                    dest: 2,
                    left: 0,
                    right: 1,
                },
                Instruction::JumpIfNot {
                    condition: 2,
                    offset: 6,
                },
                Instruction::LoadVar {
                    dest: 3,
                    var_name: acc_name,
                },
                Instruction::Return { value: 3 },
                Instruction::LoadVar {
                    dest: 4,
                    var_name: n_name,
                },
                Instruction::LoadConst {
                    dest: 5,
                    constant: one_const,
                },
                Instruction::Sub {
                    dest: 6,
                    left: 4,
                    right: 5,
                },
                Instruction::LoadVar {
                    dest: 7,
                    var_name: acc_name,
                },
                Instruction::LoadVar {
                    dest: 8,
                    var_name: n_name,
                },
                Instruction::Add {
                    dest: 7,
                    left: 7,
                    right: 8,
                },
                Instruction::TailCall {
                    function_id: 0,
                    args_start: 6,
                    args_count: 2,
                },
            ],
            register_count: 9,
            source: None,
        });

        let conf = val!({"jit": {"mode": "enabled", "threshold": 1}});
        let mut vm = make_test_vm(program, conf);
        let result = vm
            .execute_compiled_user_function(0, &[val!(5), val!(0)])
            .unwrap();
        assert_eq!(result, val!(15));
        assert!(vm.jit_has_compiled_function(0));
    }

    #[test]
    fn cached_bytecode_engine_path_triggers_jit() {
        let mut program = BytecodeProgram::new();
        let one_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!(1)));
        let x_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("x")));
        program.functions.push(FunctionInfo {
            moves: Vec::new(),
            name: "::test/add-one".to_string(),
            namespace: "::test".to_string(),
            arity: 1,
            is_variadic: false,
            param_names: vec!["x".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false],
            flow_type: None,
            instructions: vec![
                Instruction::LoadVar {
                    dest: 0,
                    var_name: x_name,
                },
                Instruction::LoadConst {
                    dest: 1,
                    constant: one_const,
                },
                Instruction::Add {
                    dest: 2,
                    left: 0,
                    right: 1,
                },
                Instruction::Return { value: 2 },
            ],
            register_count: 3,
            source: None,
        });
        let mut function_mapping = IndexMap::new();
        function_mapping.insert("::test/add-one".to_string(), 0);
        function_mapping.insert("::test/add-one/1".to_string(), 0);
        let ast_program = Program {
            namespaces: IndexMap::new(),
            current_namespace: crate::lang::ast::NsPath::new(),
        };
        let artifacts = CompilationArtifacts {
            program,
            function_mapping,
            core_functions: IndexMap::new(),
            type_implementations: IndexMap::new(),
            hot_ast: HotAst::from_program(ast_program),
        };
        let cached = Engine::artifacts_to_cached_bytecode(artifacts);
        let before = super::global_jit_compile_count();
        let conf = val!({"jit": {"mode": "enabled", "threshold": 1}});

        let result = Engine::call_function_with_cached_bytecode(
            "::test/add-one",
            &[val!(41)],
            cached,
            Some(&conf),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .expect("cached-bytecode call");

        assert_eq!(result, val!(42));
        assert!(super::global_jit_compile_count() > before);
    }

    #[test]
    fn task_cached_bytecode_engine_path_triggers_jit() {
        let mut program = BytecodeProgram::new();
        let one_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!(1)));
        let x_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("x")));
        program.functions.push(FunctionInfo {
            moves: Vec::new(),
            name: "::test/add-one".to_string(),
            namespace: "::test".to_string(),
            arity: 1,
            is_variadic: false,
            param_names: vec!["x".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false],
            flow_type: None,
            instructions: vec![
                Instruction::LoadVar {
                    dest: 0,
                    var_name: x_name,
                },
                Instruction::LoadConst {
                    dest: 1,
                    constant: one_const,
                },
                Instruction::Add {
                    dest: 2,
                    left: 0,
                    right: 1,
                },
                Instruction::Return { value: 2 },
            ],
            register_count: 3,
            source: None,
        });
        let mut function_mapping = IndexMap::new();
        function_mapping.insert("::test/add-one".to_string(), 0);
        function_mapping.insert("::test/add-one/1".to_string(), 0);
        let ast_program = Program {
            namespaces: IndexMap::new(),
            current_namespace: crate::lang::ast::NsPath::new(),
        };
        let artifacts = CompilationArtifacts {
            program,
            function_mapping,
            core_functions: IndexMap::new(),
            type_implementations: IndexMap::new(),
            hot_ast: HotAst::from_program(ast_program),
        };
        let cached = Engine::artifacts_to_cached_bytecode(artifacts);
        let before = super::global_jit_compile_count();
        let conf = val!({"jit": {"mode": "enabled", "threshold": 1}});
        let (_tx, rx) = tokio::sync::mpsc::channel(1);

        let result = Engine::call_function_with_cached_bytecode_and_task(
            "::test/add-one",
            &[val!(9)],
            cached,
            Some(&conf),
            None,
            None,
            None,
            None,
            None,
            None,
            Some(Arc::new(parking_lot::Mutex::new(rx))),
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .expect("task cached-bytecode call");

        assert_eq!(result, val!(10));
        assert!(super::global_jit_compile_count() > before);
    }

    #[test]
    fn jitted_function_can_call_known_core_wrappers() {
        let mut program = BytecodeProgram::new();
        let one_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!(1)));
        let two_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!(2)));
        let n_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("n")));

        program.functions.push(FunctionInfo {
            name: "::hot::math/add".to_string(),
            namespace: "::hot::math".to_string(),
            arity: 2,
            is_variadic: false,
            param_names: vec!["x".to_string(), "y".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false, false],
            flow_type: None,
            instructions: vec![],
            register_count: 0,
            moves: Vec::new(),
            source: None,
        });

        program.functions.push(FunctionInfo {
            moves: Vec::new(),
            name: "::test/add_three".to_string(),
            namespace: "::test".to_string(),
            arity: 1,
            is_variadic: false,
            param_names: vec!["n".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false],
            flow_type: None,
            instructions: vec![
                Instruction::LoadVar {
                    dest: 0,
                    var_name: n_name,
                },
                Instruction::LoadConst {
                    dest: 1,
                    constant: one_const,
                },
                Instruction::CallUserFunction {
                    dest: 2,
                    function_id: 0,
                    args_start: 0,
                    args_count: 2,
                },
                Instruction::LoadConst {
                    dest: 3,
                    constant: two_const,
                },
                Instruction::CallUserFunction {
                    dest: 4,
                    function_id: 0,
                    args_start: 2,
                    args_count: 2,
                },
                Instruction::Return { value: 4 },
            ],
            register_count: 5,
            source: None,
        });

        let conf = val!({"jit": {"mode": "enabled", "threshold": 1}});
        let mut vm = make_test_vm(program, conf);
        let result = vm.execute_compiled_user_function(1, &[val!(5)]).unwrap();

        assert_eq!(result, val!(8));
        assert!(vm.jit_has_compiled_function(1));
    }

    #[test]
    fn jitted_function_can_call_known_core_wrappers_with_dec() {
        let mut program = BytecodeProgram::new();
        let delta_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(Val::Dec(
            D256::from_str("1.25", Context::default()).unwrap(),
        )));
        let n_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("n")));

        program.functions.push(FunctionInfo {
            name: "::hot::math/add".to_string(),
            namespace: "::hot::math".to_string(),
            arity: 2,
            is_variadic: false,
            param_names: vec!["x".to_string(), "y".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false, false],
            flow_type: None,
            instructions: vec![],
            register_count: 0,
            moves: Vec::new(),
            source: None,
        });

        program.functions.push(FunctionInfo {
            moves: Vec::new(),
            name: "::test/add_dec_wrapper".to_string(),
            namespace: "::test".to_string(),
            arity: 1,
            is_variadic: false,
            param_names: vec!["n".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false],
            flow_type: None,
            instructions: vec![
                Instruction::LoadVar {
                    dest: 0,
                    var_name: n_name,
                },
                Instruction::LoadConst {
                    dest: 1,
                    constant: delta_const,
                },
                Instruction::CallUserFunction {
                    dest: 2,
                    function_id: 0,
                    args_start: 0,
                    args_count: 2,
                },
                Instruction::Return { value: 2 },
            ],
            register_count: 3,
            source: None,
        });

        let conf = val!({"jit": {"mode": "enabled", "threshold": 1}});
        let mut vm = make_test_vm(program, conf);
        let input = Val::Dec(D256::from_str("2.75", Context::default()).unwrap());
        let expected = Val::Dec(D256::from_str("4.00", Context::default()).unwrap());
        let result = vm.execute_compiled_user_function(1, &[input]).unwrap();

        assert_eq!(result, expected);
        assert!(vm.jit_has_compiled_function(1));
    }

    #[test]
    fn unsupported_function_falls_back_when_not_forced() {
        let mut program = BytecodeProgram::new();
        let ns_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("::test")));
        let var_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("x")));
        program.functions.push(FunctionInfo {
            moves: Vec::new(),
            name: "::test/load-global".to_string(),
            namespace: "::test".to_string(),
            arity: 0,
            is_variadic: false,
            param_names: vec![],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![],
            flow_type: None,
            instructions: vec![
                Instruction::LoadGlobal {
                    dest: 0,
                    namespace: ns_const,
                    var_name: var_const,
                },
                Instruction::Return { value: 0 },
            ],
            register_count: 1,
            source: None,
        });

        let conf = val!({"jit": {"mode": "enabled", "threshold": 1}});
        let mut vm = make_test_vm(program, conf);
        vm.insert_namespace_var("::test", "x".to_string(), val!(42));
        let result = vm.execute_compiled_user_function(0, &[]).unwrap();
        assert_eq!(result, val!(42));
        assert!(!vm.jit_has_compiled_function(0));
    }

    #[test]
    fn unsupported_function_falls_back_with_low_threshold() {
        let mut program = BytecodeProgram::new();
        let ns_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("::test")));
        let var_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("x")));
        program.functions.push(FunctionInfo {
            moves: Vec::new(),
            name: "::test/load-global".to_string(),
            namespace: "::test".to_string(),
            arity: 0,
            is_variadic: false,
            param_names: vec![],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![],
            flow_type: None,
            instructions: vec![
                Instruction::LoadGlobal {
                    dest: 0,
                    namespace: ns_const,
                    var_name: var_const,
                },
                Instruction::Return { value: 0 },
            ],
            register_count: 1,
            source: None,
        });

        let conf = val!({"jit": {"mode": "enabled", "threshold": 1}});
        let mut vm = make_test_vm(program, conf);
        vm.insert_namespace_var("::test", "x".to_string(), val!(42));
        let result = vm.execute_compiled_user_function(0, &[]).unwrap();
        assert_eq!(result, val!(42));
        assert!(!vm.jit_has_compiled_function(0));
    }

    #[test]
    fn vm_executes_jitted_self_recursive_dec_function() {
        // sum_down(n: Dec): Dec = if n < 1.0 then 0.0 else n + sum_down(n - 1.0)
        let mut program = BytecodeProgram::new();
        let one_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(Val::Dec(
            D256::from_str("1.0", Context::default()).unwrap(),
        )));
        let zero_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(Val::Dec(
            D256::from_str("0.0", Context::default()).unwrap(),
        )));
        let n_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("n")));
        program.functions.push(FunctionInfo {
            moves: Vec::new(),
            name: "::test/sum_down_dec".to_string(),
            namespace: "::test".to_string(),
            arity: 1,
            is_variadic: false,
            param_names: vec!["n".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false],
            flow_type: None,
            instructions: vec![
                // r0 = n
                Instruction::LoadVar {
                    dest: 0,
                    var_name: n_name,
                },
                // r1 = 1.0
                Instruction::LoadConst {
                    dest: 1,
                    constant: one_const,
                },
                // r2 = n < 1.0
                Instruction::Lt {
                    dest: 2,
                    left: 0,
                    right: 1,
                },
                // if not (n < 1.0) goto 6
                Instruction::JumpIfNot {
                    condition: 2,
                    offset: 6,
                },
                // base case: return 0.0
                Instruction::LoadConst {
                    dest: 3,
                    constant: zero_const,
                },
                Instruction::Return { value: 3 },
                // recursive case: r4 = n, r5 = n - 1.0
                Instruction::LoadVar {
                    dest: 4,
                    var_name: n_name,
                },
                Instruction::LoadVar {
                    dest: 5,
                    var_name: n_name,
                },
                Instruction::LoadConst {
                    dest: 6,
                    constant: one_const,
                },
                Instruction::Sub {
                    dest: 7,
                    left: 5,
                    right: 6,
                },
                // r8 = sum_down_dec(n - 1.0)
                Instruction::CallUserFunction {
                    dest: 8,
                    function_id: 0,
                    args_start: 7,
                    args_count: 1,
                },
                // r9 = n + sum_down_dec(n - 1.0)
                Instruction::Add {
                    dest: 9,
                    left: 4,
                    right: 8,
                },
                Instruction::Return { value: 9 },
            ],
            register_count: 10,
            source: None,
        });

        let conf = val!({"jit": {"mode": "enabled", "threshold": 1}});
        let mut vm = make_test_vm(program, conf);
        let input = Val::Dec(D256::from_str("5.0", Context::default()).unwrap());
        let result = vm.execute_compiled_user_function(0, &[input]).unwrap();
        let expected = Val::Dec(D256::from_str("15.0", Context::default()).unwrap());
        assert_eq!(result, expected);
        assert!(vm.jit_has_compiled_function(0));
    }

    #[test]
    fn vm_executes_jitted_self_tail_recursive_dec_function() {
        // sum_tail(n: Dec, acc: Dec): Dec = if n < 1.0 then acc else sum_tail(n - 1.0, acc + n)
        let mut program = BytecodeProgram::new();
        let one_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(Val::Dec(
            D256::from_str("1.0", Context::default()).unwrap(),
        )));
        let n_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("n")));
        let acc_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("acc")));
        program.functions.push(FunctionInfo {
            moves: Vec::new(),
            name: "::test/sum_tail_dec".to_string(),
            namespace: "::test".to_string(),
            arity: 2,
            is_variadic: false,
            param_names: vec!["n".to_string(), "acc".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false, false],
            flow_type: None,
            instructions: vec![
                // r0 = n
                Instruction::LoadVar {
                    dest: 0,
                    var_name: n_name,
                },
                // r1 = 1.0
                Instruction::LoadConst {
                    dest: 1,
                    constant: one_const,
                },
                // r2 = n < 1.0
                Instruction::Lt {
                    dest: 2,
                    left: 0,
                    right: 1,
                },
                // if not (n < 1.0) goto 6
                Instruction::JumpIfNot {
                    condition: 2,
                    offset: 6,
                },
                // base case: return acc
                Instruction::LoadVar {
                    dest: 3,
                    var_name: acc_name,
                },
                Instruction::Return { value: 3 },
                // recursive case: r4 = n - 1.0, r5 = acc + n
                Instruction::LoadVar {
                    dest: 4,
                    var_name: n_name,
                },
                Instruction::LoadConst {
                    dest: 5,
                    constant: one_const,
                },
                Instruction::Sub {
                    dest: 6,
                    left: 4,
                    right: 5,
                },
                Instruction::LoadVar {
                    dest: 7,
                    var_name: acc_name,
                },
                Instruction::LoadVar {
                    dest: 8,
                    var_name: n_name,
                },
                Instruction::Add {
                    dest: 7,
                    left: 7,
                    right: 8,
                },
                // tail call: sum_tail_dec(n - 1.0, acc + n)
                Instruction::TailCall {
                    function_id: 0,
                    args_start: 6,
                    args_count: 2,
                },
            ],
            register_count: 9,
            source: None,
        });

        let conf = val!({"jit": {"mode": "enabled", "threshold": 1}});
        let mut vm = make_test_vm(program, conf);
        let n = Val::Dec(D256::from_str("5.0", Context::default()).unwrap());
        let acc = Val::Dec(D256::from_str("0.0", Context::default()).unwrap());
        let result = vm.execute_compiled_user_function(0, &[n, acc]).unwrap();
        let expected = Val::Dec(D256::from_str("15.0", Context::default()).unwrap());
        assert_eq!(result, expected);
        assert!(vm.jit_has_compiled_function(0));
    }

    #[test]
    fn vm_executes_jitted_cross_function_call() {
        // fn#0: double(x) = x + x
        // fn#1: main(x)   = double(x)   (calls fn#0 via VM callback)
        let mut program = BytecodeProgram::new();
        let x_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("x")));

        // fn#0: double(x) = x + x
        program.functions.push(FunctionInfo {
            moves: Vec::new(),
            name: "::test/double".to_string(),
            namespace: "::test".to_string(),
            arity: 1,
            is_variadic: false,
            param_names: vec!["x".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false],
            flow_type: None,
            instructions: vec![
                Instruction::LoadVar {
                    dest: 0,
                    var_name: x_name,
                },
                Instruction::LoadVar {
                    dest: 1,
                    var_name: x_name,
                },
                Instruction::Add {
                    dest: 2,
                    left: 0,
                    right: 1,
                },
                Instruction::Return { value: 2 },
            ],
            register_count: 3,
            source: None,
        });

        // fn#1: main(x) = double(x)
        program.functions.push(FunctionInfo {
            moves: Vec::new(),
            name: "::test/main".to_string(),
            namespace: "::test".to_string(),
            arity: 1,
            is_variadic: false,
            param_names: vec!["x".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false],
            flow_type: None,
            instructions: vec![
                Instruction::LoadVar {
                    dest: 0,
                    var_name: x_name,
                },
                Instruction::CallUserFunction {
                    dest: 1,
                    function_id: 0,
                    args_start: 0,
                    args_count: 1,
                },
                Instruction::Return { value: 1 },
            ],
            register_count: 2,
            source: None,
        });

        let conf = val!({"jit": {"mode": "enabled", "threshold": 1}});
        let mut vm = make_test_vm(program, conf);
        // main(5) = double(5) = 10
        let result = vm.execute_compiled_user_function(1, &[val!(5)]).unwrap();
        assert_eq!(result, val!(10));
        assert!(vm.jit_has_compiled_function(1));
    }

    #[test]
    fn vm_executes_jitted_cross_function_with_arithmetic() {
        // fn#0: double(x) = x + x
        // fn#1: main(x)   = double(x) + 1   (arithmetic on VM callback result)
        let mut program = BytecodeProgram::new();
        let one_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!(1)));
        let x_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("x")));

        program.functions.push(FunctionInfo {
            moves: Vec::new(),
            name: "::test/double".to_string(),
            namespace: "::test".to_string(),
            arity: 1,
            is_variadic: false,
            param_names: vec!["x".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false],
            flow_type: None,
            instructions: vec![
                Instruction::LoadVar {
                    dest: 0,
                    var_name: x_name,
                },
                Instruction::LoadVar {
                    dest: 1,
                    var_name: x_name,
                },
                Instruction::Add {
                    dest: 2,
                    left: 0,
                    right: 1,
                },
                Instruction::Return { value: 2 },
            ],
            register_count: 3,
            source: None,
        });

        program.functions.push(FunctionInfo {
            moves: Vec::new(),
            name: "::test/main".to_string(),
            namespace: "::test".to_string(),
            arity: 1,
            is_variadic: false,
            param_names: vec!["x".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false],
            flow_type: None,
            instructions: vec![
                Instruction::LoadVar {
                    dest: 0,
                    var_name: x_name,
                },
                Instruction::CallUserFunction {
                    dest: 1,
                    function_id: 0,
                    args_start: 0,
                    args_count: 1,
                },
                Instruction::LoadConst {
                    dest: 2,
                    constant: one_const,
                },
                Instruction::Add {
                    dest: 3,
                    left: 1,
                    right: 2,
                },
                Instruction::Return { value: 3 },
            ],
            register_count: 4,
            source: None,
        });

        let conf = val!({"jit": {"mode": "enabled", "threshold": 1}});
        let mut vm = make_test_vm(program, conf);
        // double(5) + 1 = 11 (preserves Int type through OwnedVal general helper)
        let result = vm.execute_compiled_user_function(1, &[val!(5)]).unwrap();
        assert_eq!(result, val!(11));
    }

    #[test]
    fn benchmark_jit_tail_recursive_sum() {
        // sum_tail(n, acc): if n < 1 then acc else sum_tail(n-1, acc+n)
        // Uses JIT-only instructions (Lt, Sub) so this only tests JIT performance
        let mut program = BytecodeProgram::new();
        let one_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!(1)));
        let n_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("n")));
        let acc_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("acc")));
        program.functions.push(FunctionInfo {
            moves: Vec::new(),
            name: "::test/sum_tail".to_string(),
            namespace: "::test".to_string(),
            arity: 2,
            is_variadic: false,
            param_names: vec!["n".to_string(), "acc".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false, false],
            flow_type: None,
            instructions: vec![
                Instruction::LoadVar {
                    dest: 0,
                    var_name: n_name,
                },
                Instruction::LoadConst {
                    dest: 1,
                    constant: one_const,
                },
                Instruction::Lt {
                    dest: 2,
                    left: 0,
                    right: 1,
                },
                Instruction::JumpIfNot {
                    condition: 2,
                    offset: 6,
                },
                Instruction::LoadVar {
                    dest: 3,
                    var_name: acc_name,
                },
                Instruction::Return { value: 3 },
                Instruction::LoadVar {
                    dest: 4,
                    var_name: n_name,
                },
                Instruction::LoadConst {
                    dest: 5,
                    constant: one_const,
                },
                Instruction::Sub {
                    dest: 6,
                    left: 4,
                    right: 5,
                },
                Instruction::LoadVar {
                    dest: 7,
                    var_name: acc_name,
                },
                Instruction::LoadVar {
                    dest: 8,
                    var_name: n_name,
                },
                Instruction::Add {
                    dest: 7,
                    left: 7,
                    right: 8,
                },
                Instruction::TailCall {
                    function_id: 0,
                    args_start: 6,
                    args_count: 2,
                },
            ],
            register_count: 9,
            source: None,
        });

        let conf = val!({"jit": {"mode": "enabled", "threshold": 1}});
        let mut vm = make_test_vm(program, conf);

        // Warmup
        let _ = vm
            .execute_compiled_user_function(0, &[val!(1000i64), val!(0)])
            .unwrap();

        for n in [10_000i64, 100_000, 1_000_000] {
            let start = std::time::Instant::now();
            let result = vm
                .execute_compiled_user_function(0, &[val!(n), val!(0)])
                .unwrap();
            let elapsed = start.elapsed();
            let expected = n * (n + 1) / 2;
            assert_eq!(result, val!(expected));
            eprintln!("  sum_tail({}): {:?}", n, elapsed);
        }
        eprintln!("  (compare: VM sum-tail(100000) = ~1259ms from Hot CLI)");
    }

    #[test]
    fn benchmark_jit_self_recursive_sum() {
        // sum_down(n): if n < 1 then 0 else n + sum_down(n-1)
        let mut program = BytecodeProgram::new();
        let one_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!(1)));
        let zero_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!(0)));
        let n_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("n")));
        program.functions.push(FunctionInfo {
            moves: Vec::new(),
            name: "::test/sum_down".to_string(),
            namespace: "::test".to_string(),
            arity: 1,
            is_variadic: false,
            param_names: vec!["n".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false],
            flow_type: None,
            instructions: vec![
                Instruction::LoadVar {
                    dest: 0,
                    var_name: n_name,
                },
                Instruction::LoadConst {
                    dest: 1,
                    constant: one_const,
                },
                Instruction::Lt {
                    dest: 2,
                    left: 0,
                    right: 1,
                },
                Instruction::JumpIfNot {
                    condition: 2,
                    offset: 6,
                },
                Instruction::LoadConst {
                    dest: 3,
                    constant: zero_const,
                },
                Instruction::Return { value: 3 },
                Instruction::LoadVar {
                    dest: 4,
                    var_name: n_name,
                },
                Instruction::LoadVar {
                    dest: 5,
                    var_name: n_name,
                },
                Instruction::LoadConst {
                    dest: 6,
                    constant: one_const,
                },
                Instruction::Sub {
                    dest: 7,
                    left: 5,
                    right: 6,
                },
                Instruction::CallUserFunction {
                    dest: 8,
                    function_id: 0,
                    args_start: 7,
                    args_count: 1,
                },
                Instruction::Add {
                    dest: 9,
                    left: 4,
                    right: 8,
                },
                Instruction::Return { value: 9 },
            ],
            register_count: 10,
            source: None,
        });

        // As deep as the depth cap lets compiled recursion go, as it lets
        // the interpreter's.
        let n = crate::lang::runtime::vm::max_recursion_depth() as i64 - 1;
        let conf = val!({"jit": {"mode": "enabled", "threshold": 1}});

        // Production always runs the VM on VM_THREAD_STACK_SIZE threads (see
        // vm.rs / coll.rs spawns); the test harness thread is far smaller —
        // 20k non-tail JIT frames overflow the ~1 MB Windows default, and the
        // stack guard budget is calibrated for VM-sized threads.
        std::thread::Builder::new()
            .stack_size(super::VM_THREAD_STACK_SIZE)
            .spawn(move || {
                let mut vm = make_test_vm(program, conf);

                // Warmup
                let _ = vm
                    .execute_compiled_user_function(0, &[val!(100i64)])
                    .unwrap();

                let start = std::time::Instant::now();
                let result = vm.execute_compiled_user_function(0, &[val!(n)]).unwrap();
                let elapsed = start.elapsed();

                let expected = n * (n + 1) / 2;
                assert_eq!(result, val!(expected));

                eprintln!("\n=== JIT self-recursive sum_down({}) ===", n);
                eprintln!("  Time: {:?}", elapsed);
                eprintln!("  Calls: ~{}", n);
            })
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn jit_inlines_known_lazy_branch_call() {
        use crate::lang::bytecode::LambdaInfo;

        // Test: max(a, b) = if(gt(a, b), a, b) — using thunks for the lazy branches.
        // Generic lazy calls can compile through the VM callback, but inlining
        // a branch selector is only sound for a function whose semantics are known.
        let mut program = BytecodeProgram::new();
        let a_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("a")));
        let b_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("b")));
        let if_name = program.constants.len() as u32;
        program.constants.push(Constant::FunctionRef("if".into()));

        // Thunk for "then" branch: { a }  (just returns captured var a)
        let then_thunk = LambdaInfo::from(crate::lang::bytecode::LambdaParts {
            parameters: vec![],
            instructions: vec![
                Instruction::LoadVar {
                    dest: 0,
                    var_name: a_name,
                },
                Instruction::Return { value: 0 },
            ],
            register_count: 1,
            moves: Vec::new(),
            capture_vars: vec!["a".to_string()],
            closure_env: AHashMap::new(),
            defining_namespace: "::test".to_string(),
            is_lazy_param: true,
            structural_hash_cache: Default::default(),
            defining_frame: None,
            result_params: Vec::new(),
            overloads: None,
        });

        // Thunk for "else" branch: { b }
        let else_thunk = LambdaInfo::from(crate::lang::bytecode::LambdaParts {
            parameters: vec![],
            instructions: vec![
                Instruction::LoadVar {
                    dest: 0,
                    var_name: b_name,
                },
                Instruction::Return { value: 0 },
            ],
            register_count: 1,
            moves: Vec::new(),
            capture_vars: vec!["b".to_string()],
            closure_env: AHashMap::new(),
            defining_namespace: "::test".to_string(),
            is_lazy_param: true,
            structural_hash_cache: Default::default(),
            defining_frame: None,
            result_params: Vec::new(),
            overloads: None,
        });

        let then_const = program.constants.len() as u32;
        program
            .constants
            .push(Constant::Val(Val::Box(Box::new(then_thunk))));
        let else_const = program.constants.len() as u32;
        program
            .constants
            .push(Constant::Val(Val::Box(Box::new(else_thunk))));

        // Function 0: max(a, b)
        program.functions.push(FunctionInfo {
            moves: Vec::new(),
            name: "::test/max".to_string(),
            namespace: "::test".to_string(),
            arity: 2,
            is_variadic: false,
            param_names: vec!["a".to_string(), "b".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false, false],
            flow_type: None,
            instructions: vec![
                // r0 = a, r1 = b
                Instruction::LoadVar {
                    dest: 0,
                    var_name: a_name,
                },
                Instruction::LoadVar {
                    dest: 1,
                    var_name: b_name,
                },
                // r2 = gt(a, b)
                Instruction::Gt {
                    dest: 2,
                    left: 0,
                    right: 1,
                },
                // r3 = then thunk, r4 = else thunk
                Instruction::LoadConst {
                    dest: 3,
                    constant: then_const,
                },
                Instruction::LoadConst {
                    dest: 4,
                    constant: else_const,
                },
                // r6 = if(r2, r3, r4) — named call that resolves to function 1.
                Instruction::LoadConst {
                    dest: 5,
                    constant: if_name,
                },
                Instruction::Call {
                    dest: 6,
                    function: 5,
                    args_start: 2,
                    args_count: 3,
                },
                Instruction::Return { value: 6 },
            ],
            register_count: 7,
            source: None,
        });

        // Function 1: if(pred, lazy then, lazy else)
        // This needs to exist in the program so the JIT can read lazy_params.
        program.functions.push(FunctionInfo {
            name: "::hot::bool/if".to_string(),
            namespace: "::hot::bool".to_string(),
            arity: 3,
            is_variadic: false,
            param_names: vec!["pred".to_string(), "then".to_string(), "else".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false, true, true],
            flow_type: None,
            instructions: vec![],
            register_count: 0,
            moves: Vec::new(),
            source: None,
        });

        // `if` is a core function: that is what the unqualified call reaches.
        let mut core_functions = IndexMap::<String, FunctionId>::new();
        core_functions.insert("::hot::bool/if".to_string(), 1);
        let conf = val!({"jit": {"mode": "enabled", "threshold": 1}});
        let mut vm = VirtualMachine::new(
            Arc::new(program),
            None,
            Arc::new(IndexMap::<String, FunctionId>::new()),
            Arc::new(core_functions),
            Arc::new(IndexMap::<(String, String), String>::new()),
            Arc::new(CoreVariableRegistry::new()),
            Some(conf),
        );
        assert_eq!(
            vm.execute_compiled_user_function(0, &[val!(10), val!(5)])
                .unwrap(),
            val!(10)
        );
        assert_eq!(
            vm.execute_compiled_user_function(0, &[val!(3), val!(7)])
                .unwrap(),
            val!(7)
        );
        assert!(vm.jit_has_compiled_function(0));
    }

    #[test]
    fn jit_inlines_fib_recursive_with_if_thunks() {
        use crate::lang::bytecode::LambdaInfo;

        // fib(n) = if(lte(n, 1), n, add(fib(sub(n,1)), fib(sub(n,2))))
        let mut program = BytecodeProgram::new();
        let n_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("n")));
        let one_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!(1)));
        let two_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!(2)));

        // "then" thunk: { n }
        let then_thunk = LambdaInfo::from(crate::lang::bytecode::LambdaParts {
            parameters: vec![],
            instructions: vec![
                Instruction::LoadVar {
                    dest: 0,
                    var_name: n_name,
                },
                Instruction::Return { value: 0 },
            ],
            register_count: 1,
            moves: Vec::new(),
            capture_vars: vec!["n".to_string()],
            closure_env: AHashMap::new(),
            defining_namespace: "::test".to_string(),
            is_lazy_param: true,
            structural_hash_cache: Default::default(),
            defining_frame: None,
            result_params: Vec::new(),
            overloads: None,
        });

        // "else" thunk: { add(fib(sub(n, 1)), fib(sub(n, 2))) }
        let else_thunk = LambdaInfo::from(crate::lang::bytecode::LambdaParts {
            moves: Vec::new(),
            parameters: vec![],
            instructions: vec![
                Instruction::LoadVar {
                    dest: 0,
                    var_name: n_name,
                }, // r0 = n
                Instruction::LoadConst {
                    dest: 1,
                    constant: one_const,
                }, // r1 = 1
                Instruction::Sub {
                    dest: 2,
                    left: 0,
                    right: 1,
                }, // r2 = n - 1
                Instruction::CallUserFunction {
                    dest: 3,
                    function_id: 0,
                    args_start: 2,
                    args_count: 1,
                }, // r3 = fib(n-1)
                Instruction::LoadVar {
                    dest: 4,
                    var_name: n_name,
                }, // r4 = n
                Instruction::LoadConst {
                    dest: 5,
                    constant: two_const,
                }, // r5 = 2
                Instruction::Sub {
                    dest: 6,
                    left: 4,
                    right: 5,
                }, // r6 = n - 2
                Instruction::CallUserFunction {
                    dest: 7,
                    function_id: 0,
                    args_start: 6,
                    args_count: 1,
                }, // r7 = fib(n-2)
                Instruction::Add {
                    dest: 8,
                    left: 3,
                    right: 7,
                }, // r8 = fib(n-1) + fib(n-2)
                Instruction::Return { value: 8 },
            ],
            register_count: 9,
            capture_vars: vec!["n".to_string()],
            closure_env: AHashMap::new(),
            defining_namespace: "::test".to_string(),
            is_lazy_param: true,
            structural_hash_cache: Default::default(),
            defining_frame: None,
            result_params: Vec::new(),
            overloads: None,
        });

        let then_const = program.constants.len() as u32;
        program
            .constants
            .push(Constant::Val(Val::Box(Box::new(then_thunk))));
        let else_const = program.constants.len() as u32;
        program
            .constants
            .push(Constant::Val(Val::Box(Box::new(else_thunk))));

        // Function 0: fib(n: Int) -> Int
        // lte(n, 1) is done inline with Lt + Not (lte = not(gt))
        // Actually let's use Gt for simplicity: if(gt(n, 1), else_thunk, then_thunk) -- swap order
        // Or better: just use Gt(1, n) which is lt(n, 1)... no.
        // Let's use: r0=n, r1=1, r2=Gt(r0, r1) → n > 1
        // if(n > 1, else_thunk, then_thunk)
        // Wait, we need lte(n,1) as the pred. lte(n,1) = !gt(n,1).
        // Simpler: Lt(n, 2) means n < 2, which for Int is equivalent to n <= 1.
        program.functions.push(FunctionInfo {
            moves: Vec::new(),
            name: "::test/fib".to_string(),
            namespace: "::test".to_string(),
            arity: 1,
            is_variadic: false,
            param_names: vec!["n".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false],
            flow_type: None,
            instructions: vec![
                Instruction::LoadVar {
                    dest: 0,
                    var_name: n_name,
                },
                Instruction::LoadConst {
                    dest: 1,
                    constant: two_const,
                },
                Instruction::Lt {
                    dest: 2,
                    left: 0,
                    right: 1,
                }, // n < 2 (i.e., n <= 1)
                Instruction::LoadConst {
                    dest: 3,
                    constant: then_const,
                }, // then thunk: { n }
                Instruction::LoadConst {
                    dest: 4,
                    constant: else_const,
                }, // else thunk: { fib(n-1)+fib(n-2) }
                Instruction::CallUserFunction {
                    dest: 5,
                    function_id: 1,
                    args_start: 2,
                    args_count: 3,
                },
                Instruction::Return { value: 5 },
            ],
            register_count: 6,
            source: None,
        });

        // Function 1: if(pred, lazy then, lazy else)
        program.functions.push(FunctionInfo {
            name: "::hot::bool/if".to_string(),
            namespace: "::hot::bool".to_string(),
            arity: 3,
            is_variadic: false,
            param_names: vec!["pred".to_string(), "then".to_string(), "else".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false, true, true],
            flow_type: None,
            instructions: vec![],
            register_count: 0,
            moves: Vec::new(),
            source: None,
        });

        let conf = val!({"jit": {"mode": "enabled", "threshold": 1}});
        let mut vm = make_test_vm(program, conf);

        assert_eq!(
            vm.execute_compiled_user_function(0, &[val!(0)]).unwrap(),
            val!(0)
        );
        assert_eq!(
            vm.execute_compiled_user_function(0, &[val!(1)]).unwrap(),
            val!(1)
        );
        assert_eq!(
            vm.execute_compiled_user_function(0, &[val!(5)]).unwrap(),
            val!(5)
        );
        assert_eq!(
            vm.execute_compiled_user_function(0, &[val!(10)]).unwrap(),
            val!(55)
        );
        assert!(vm.jit_has_compiled_function(0));
    }

    #[test]
    fn jit_returns_owned_values_for_lazy_branch_results() {
        use crate::lang::bytecode::LambdaInfo;

        let mut program = BytecodeProgram::new();
        let flag_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("flag")));
        let admin_value = program.constants.len() as u32;
        program
            .constants
            .push(Constant::Val(val!({"role": "admin"})));
        let member_value = program.constants.len() as u32;
        program
            .constants
            .push(Constant::Val(val!({"role": "member"})));

        let then_thunk = LambdaInfo::from(crate::lang::bytecode::LambdaParts {
            parameters: vec![],
            instructions: vec![
                Instruction::LoadConst {
                    dest: 0,
                    constant: admin_value,
                },
                Instruction::Return { value: 0 },
            ],
            register_count: 1,
            moves: Vec::new(),
            capture_vars: vec![],
            closure_env: AHashMap::new(),
            defining_namespace: "::test".to_string(),
            is_lazy_param: true,
            structural_hash_cache: Default::default(),
            defining_frame: None,
            result_params: Vec::new(),
            overloads: None,
        });
        let else_thunk = LambdaInfo::from(crate::lang::bytecode::LambdaParts {
            parameters: vec![],
            instructions: vec![
                Instruction::LoadConst {
                    dest: 0,
                    constant: member_value,
                },
                Instruction::Return { value: 0 },
            ],
            register_count: 1,
            moves: Vec::new(),
            capture_vars: vec![],
            closure_env: AHashMap::new(),
            defining_namespace: "::test".to_string(),
            is_lazy_param: true,
            structural_hash_cache: Default::default(),
            defining_frame: None,
            result_params: Vec::new(),
            overloads: None,
        });
        let then_const = program.constants.len() as u32;
        program
            .constants
            .push(Constant::Val(Val::Box(Box::new(then_thunk))));
        let else_const = program.constants.len() as u32;
        program
            .constants
            .push(Constant::Val(Val::Box(Box::new(else_thunk))));

        program.functions.push(FunctionInfo {
            moves: Vec::new(),
            name: "::test/choose-role".to_string(),
            namespace: "::test".to_string(),
            arity: 1,
            is_variadic: false,
            param_names: vec!["flag".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false],
            flow_type: None,
            instructions: vec![
                Instruction::LoadVar {
                    dest: 0,
                    var_name: flag_name,
                },
                Instruction::LoadConst {
                    dest: 1,
                    constant: then_const,
                },
                Instruction::LoadConst {
                    dest: 2,
                    constant: else_const,
                },
                Instruction::CallUserFunction {
                    dest: 3,
                    function_id: 1,
                    args_start: 0,
                    args_count: 3,
                },
                Instruction::Return { value: 3 },
            ],
            register_count: 4,
            source: None,
        });

        program.functions.push(FunctionInfo {
            name: "::hot::bool/if".to_string(),
            namespace: "::hot::bool".to_string(),
            arity: 3,
            is_variadic: false,
            param_names: vec!["pred".to_string(), "then".to_string(), "else".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false, true, true],
            flow_type: None,
            instructions: vec![],
            register_count: 0,
            moves: Vec::new(),
            source: None,
        });

        let jit_conf = val!({"jit": {"mode": "enabled", "threshold": 1}});
        let mut jit_vm = make_test_vm(program, jit_conf);

        let admin = jit_vm
            .execute_compiled_user_function(0, &[val!(true)])
            .unwrap();
        assert_eq!(admin, val!({"role": "admin"}));

        let member = jit_vm
            .execute_compiled_user_function(0, &[val!(false)])
            .unwrap();
        assert_eq!(member, val!({"role": "member"}));
        assert!(jit_vm.jit_has_compiled_function(0));
    }

    #[test]
    fn jit_compiles_generic_lazy_call_via_vm_callback() {
        use crate::lang::bytecode::LambdaInfo;

        let mut program = BytecodeProgram::new();
        let pred_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("pred")));
        let ignored_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("ignored")));
        let result_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!(99)));

        let lazy_arg = LambdaInfo::from(crate::lang::bytecode::LambdaParts {
            parameters: vec![],
            instructions: vec![
                Instruction::LoadConst {
                    dest: 0,
                    constant: ignored_const,
                },
                Instruction::Return { value: 0 },
            ],
            register_count: 1,
            moves: Vec::new(),
            capture_vars: vec![],
            closure_env: AHashMap::new(),
            defining_namespace: "::test".to_string(),
            is_lazy_param: true,
            structural_hash_cache: Default::default(),
            defining_frame: None,
            result_params: Vec::new(),
            overloads: None,
        });
        let lazy_const = program.constants.len() as u32;
        program
            .constants
            .push(Constant::Val(Val::Box(Box::new(lazy_arg))));

        program.functions.push(FunctionInfo {
            moves: Vec::new(),
            name: "::test/calls-lazy-helper".to_string(),
            namespace: "::test".to_string(),
            arity: 1,
            is_variadic: false,
            param_names: vec!["pred".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false],
            flow_type: None,
            instructions: vec![
                Instruction::LoadVar {
                    dest: 0,
                    var_name: pred_name,
                },
                Instruction::LoadConst {
                    dest: 1,
                    constant: lazy_const,
                },
                Instruction::CallUserFunction {
                    dest: 2,
                    function_id: 1,
                    args_start: 0,
                    args_count: 2,
                },
                Instruction::Return { value: 2 },
            ],
            register_count: 3,
            source: None,
        });

        program.functions.push(FunctionInfo {
            moves: Vec::new(),
            name: "::test/lazy-helper".to_string(),
            namespace: "::test".to_string(),
            arity: 2,
            is_variadic: false,
            param_names: vec!["pred".to_string(), "value".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false, true],
            flow_type: None,
            instructions: vec![
                Instruction::LoadConst {
                    dest: 0,
                    constant: result_const,
                },
                Instruction::Return { value: 0 },
            ],
            register_count: 1,
            source: None,
        });

        let conf = val!({"jit": {"mode": "enabled", "threshold": 1}});
        let mut vm = make_test_vm(program, conf);
        assert_eq!(
            vm.execute_compiled_user_function(0, &[val!(true)]).unwrap(),
            val!(99)
        );
        assert!(vm.jit_has_compiled_function(0));
    }

    #[test]
    fn jit_bails_on_unconsumed_lazy_thunk_shape() {
        use crate::lang::bytecode::LambdaInfo;

        let mut program = BytecodeProgram::new();
        let value_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("unused")));
        let thunk = LambdaInfo::from(crate::lang::bytecode::LambdaParts {
            parameters: vec![],
            instructions: vec![
                Instruction::LoadConst {
                    dest: 0,
                    constant: value_const,
                },
                Instruction::Return { value: 0 },
            ],
            register_count: 1,
            moves: Vec::new(),
            capture_vars: vec![],
            closure_env: AHashMap::new(),
            defining_namespace: "::test".to_string(),
            is_lazy_param: true,
            structural_hash_cache: Default::default(),
            defining_frame: None,
            result_params: Vec::new(),
            overloads: None,
        });
        let thunk_const = program.constants.len() as u32;
        program
            .constants
            .push(Constant::Val(Val::Box(Box::new(thunk))));
        program.functions.push(FunctionInfo {
            moves: Vec::new(),
            name: "::test/returns-thunk".to_string(),
            namespace: "::test".to_string(),
            arity: 0,
            is_variadic: false,
            param_names: vec![],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![],
            flow_type: None,
            instructions: vec![
                Instruction::LoadConst {
                    dest: 0,
                    constant: thunk_const,
                },
                Instruction::Return { value: 0 },
            ],
            register_count: 1,
            source: None,
        });

        let sig = TypeSig::from_args(&[]);
        let err = match compile_supported_function(
            &program,
            0,
            &program.functions[0],
            &sig,
            CallNames::default(),
        ) {
            Ok(_) => panic!("unconsumed lazy thunk should not compile"),
            Err(err) => err,
        };
        assert!(
            err.contains("lazy thunk bytecode shape"),
            "unexpected bailout: {err}"
        );
    }

    #[test]
    fn jit_bails_when_lazy_thunk_escapes_into_vec() {
        use crate::lang::bytecode::LambdaInfo;

        let mut program = BytecodeProgram::new();
        let value_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("escaped")));
        let thunk = LambdaInfo::from(crate::lang::bytecode::LambdaParts {
            parameters: vec![],
            instructions: vec![
                Instruction::LoadConst {
                    dest: 0,
                    constant: value_const,
                },
                Instruction::Return { value: 0 },
            ],
            register_count: 1,
            moves: Vec::new(),
            capture_vars: vec![],
            closure_env: AHashMap::new(),
            defining_namespace: "::test".to_string(),
            is_lazy_param: true,
            structural_hash_cache: Default::default(),
            defining_frame: None,
            result_params: Vec::new(),
            overloads: None,
        });
        let thunk_const = program.constants.len() as u32;
        program
            .constants
            .push(Constant::Val(Val::Box(Box::new(thunk))));
        program.functions.push(FunctionInfo {
            moves: Vec::new(),
            name: "::test/vec-with-thunk".to_string(),
            namespace: "::test".to_string(),
            arity: 0,
            is_variadic: false,
            param_names: vec![],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![],
            flow_type: None,
            instructions: vec![
                Instruction::LoadConst {
                    dest: 0,
                    constant: thunk_const,
                },
                Instruction::MakeVec {
                    dest: 1,
                    elements_start: 0,
                    count: 1,
                },
                Instruction::Return { value: 1 },
            ],
            register_count: 2,
            source: None,
        });

        let sig = TypeSig::from_args(&[]);
        let err = match compile_supported_function(
            &program,
            0,
            &program.functions[0],
            &sig,
            CallNames::default(),
        ) {
            Ok(_) => panic!("lazy thunk escape should not compile"),
            Err(err) => err,
        };
        assert!(
            err.contains("lazy thunk bytecode shape"),
            "unexpected bailout: {err}"
        );
    }

    #[test]
    fn jit_matches_interpreter_for_owned_const_return() {
        let mut program = BytecodeProgram::new();
        let value_const = program.constants.len() as u32;
        program
            .constants
            .push(Constant::Val(val!({"kind": "owned"})));
        program.functions.push(FunctionInfo {
            moves: Vec::new(),
            name: "::test/owned-return".to_string(),
            namespace: "::test".to_string(),
            arity: 0,
            is_variadic: false,
            param_names: vec![],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![],
            flow_type: None,
            instructions: vec![
                Instruction::LoadConst {
                    dest: 0,
                    constant: value_const,
                },
                Instruction::Return { value: 0 },
            ],
            register_count: 1,
            source: None,
        });

        let interp_conf = val!({"jit": {"mode": "disabled", "threshold": 1}});
        let jit_conf = val!({"jit": {"mode": "enabled", "threshold": 1}});
        let mut interp_vm = make_test_vm(program.clone(), interp_conf);
        let mut jit_vm = make_test_vm(program, jit_conf);

        let interp = interp_vm.execute_compiled_user_function(0, &[]).unwrap();
        let jitted = jit_vm.execute_compiled_user_function(0, &[]).unwrap();
        assert_eq!(jitted, interp);
        assert!(jit_vm.jit_has_compiled_function(0));
    }

    #[test]
    fn jit_matches_interpreter_for_non_lazy_hotlib_call() {
        let mut program = BytecodeProgram::new();
        let function_const = program.constants.len() as u32;
        program
            .constants
            .push(Constant::Val(val!("::hot::coll/length")));
        let xs_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("xs")));
        program.functions.push(FunctionInfo {
            moves: Vec::new(),
            name: "::test/length-of".to_string(),
            namespace: "::test".to_string(),
            arity: 1,
            is_variadic: false,
            param_names: vec!["xs".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false],
            flow_type: None,
            instructions: vec![
                Instruction::LoadConst {
                    dest: 0,
                    constant: function_const,
                },
                Instruction::LoadVar {
                    dest: 1,
                    var_name: xs_name,
                },
                Instruction::MakeVec {
                    dest: 2,
                    elements_start: 1,
                    count: 1,
                },
                Instruction::CallLibBuiltin {
                    dest: 3,
                    function: 0,
                    args: 2,
                },
                // A body of the call alone runs without its code (see
                // `native_wrapper`).
                Instruction::MakeVec {
                    dest: 4,
                    elements_start: 3,
                    count: 1,
                },
                Instruction::Return { value: 4 },
            ],
            register_count: 5,
            source: None,
        });

        let interp_conf = val!({"jit": {"mode": "disabled", "threshold": 1}});
        let jit_conf = val!({"jit": {"mode": "enabled", "threshold": 1}});
        let mut interp_vm = make_test_vm(program.clone(), interp_conf);
        let mut jit_vm = make_test_vm(program, jit_conf);
        let args = [val!([1, 2, 3, 4])];

        let interp = interp_vm.execute_compiled_user_function(0, &args).unwrap();
        let jitted = jit_vm.execute_compiled_user_function(0, &args).unwrap();
        assert_eq!(jitted, interp);
        assert_eq!(jitted, val!([4]));
        assert!(jit_vm.jit_has_compiled_function(0));
    }

    #[test]
    fn jit_bails_on_jit_bailout_hotlib_policy() {
        let mut program = BytecodeProgram::new();
        let function_const = program.constants.len() as u32;
        program
            .constants
            .push(Constant::Val(val!("::hot::store/put")));
        program.functions.push(FunctionInfo {
            moves: Vec::new(),
            name: "::test/store-put-wrapper".to_string(),
            namespace: "::test".to_string(),
            arity: 0,
            is_variadic: false,
            param_names: vec![],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![],
            flow_type: None,
            instructions: vec![
                Instruction::LoadConst {
                    dest: 0,
                    constant: function_const,
                },
                Instruction::MakeVec {
                    dest: 1,
                    elements_start: 0,
                    count: 0,
                },
                Instruction::CallLibBuiltin {
                    dest: 2,
                    function: 0,
                    args: 1,
                },
                Instruction::Return { value: 2 },
            ],
            register_count: 3,
            source: None,
        });

        let sig = TypeSig::from_args(&[]);
        let err = match compile_supported_function(
            &program,
            0,
            &program.functions[0],
            &sig,
            CallNames::default(),
        ) {
            Ok(_) => panic!("JIT bailout hotlib wrapper should not compile"),
            Err(err) => err,
        };
        assert!(err.contains("hotlib_policy"), "unexpected bailout: {err}");

        program.functions.push(FunctionInfo {
            moves: Vec::new(),
            name: "::test/calls-vm-aware-hotlib-wrapper".to_string(),
            namespace: "::test".to_string(),
            arity: 0,
            is_variadic: false,
            param_names: vec![],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![],
            flow_type: None,
            instructions: vec![
                Instruction::CallUserFunction {
                    dest: 0,
                    function_id: 0,
                    args_start: 0,
                    args_count: 0,
                },
                Instruction::Return { value: 0 },
            ],
            register_count: 1,
            source: None,
        });
        // Its caller compiles, and calls it through the VM.
        let compiled = compile_supported_function(
            &program,
            1,
            &program.functions[1],
            &sig,
            CallNames::default(),
        );
        assert!(
            compiled.is_ok(),
            "caller of an interpreter-only wrapper should compile: {:?}",
            compiled.err()
        );
    }

    #[test]
    fn jit_allows_vm_callback_hotlib_policy() {
        let mut program = BytecodeProgram::new();
        let function_const = program.constants.len() as u32;
        program
            .constants
            .push(Constant::Val(val!("::hot::coll/reduce")));
        program.functions.push(FunctionInfo {
            moves: Vec::new(),
            name: "::test/reduce-wrapper".to_string(),
            namespace: "::test".to_string(),
            arity: 0,
            is_variadic: false,
            param_names: vec![],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![],
            flow_type: None,
            instructions: vec![
                Instruction::LoadConst {
                    dest: 0,
                    constant: function_const,
                },
                Instruction::MakeVec {
                    dest: 1,
                    elements_start: 0,
                    count: 0,
                },
                Instruction::CallLibBuiltin {
                    dest: 2,
                    function: 0,
                    args: 1,
                },
                Instruction::Return { value: 2 },
            ],
            register_count: 3,
            source: None,
        });

        let sig = TypeSig::from_args(&[]);
        let result = compile_supported_function(
            &program,
            0,
            &program.functions[0],
            &sig,
            CallNames::default(),
        );
        assert!(
            result.is_ok(),
            "VM callback hotlib policy should compile: {:?}",
            result.err()
        );
    }

    #[test]
    fn jit_compiles_str_starts_with() {
        let mut program = BytecodeProgram::new();
        let hello_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("hello world")));
        let prefix_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("hello")));
        let bad_prefix_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("world")));

        program.functions.push(FunctionInfo {
            moves: Vec::new(),
            name: "::test/starts-with-hello".to_string(),
            namespace: "::test".to_string(),
            arity: 0,
            is_variadic: false,
            param_names: vec![],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![],
            flow_type: None,
            instructions: vec![
                Instruction::LoadConst {
                    dest: 0,
                    constant: hello_const,
                },
                Instruction::LoadConst {
                    dest: 1,
                    constant: prefix_const,
                },
                Instruction::StrStartsWith {
                    dest: 2,
                    string: 0,
                    prefix: 1,
                },
                Instruction::Return { value: 2 },
            ],
            register_count: 3,
            source: None,
        });

        program.functions.push(FunctionInfo {
            moves: Vec::new(),
            name: "::test/starts-with-world".to_string(),
            namespace: "::test".to_string(),
            arity: 0,
            is_variadic: false,
            param_names: vec![],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![],
            flow_type: None,
            instructions: vec![
                Instruction::LoadConst {
                    dest: 0,
                    constant: hello_const,
                },
                Instruction::LoadConst {
                    dest: 1,
                    constant: bad_prefix_const,
                },
                Instruction::StrStartsWith {
                    dest: 2,
                    string: 0,
                    prefix: 1,
                },
                Instruction::Return { value: 2 },
            ],
            register_count: 3,
            source: None,
        });

        let conf = val!({"jit": {"mode": "enabled", "threshold": 1}});
        let mut vm = make_test_vm(program, conf);
        assert_eq!(
            vm.execute_compiled_user_function(0, &[]).unwrap(),
            val!(true)
        );
        assert_eq!(
            vm.execute_compiled_user_function(1, &[]).unwrap(),
            val!(false)
        );
    }

    #[test]
    fn jit_div_by_zero_propagates_error_not_panic() {
        let mut program = BytecodeProgram::new();
        let zero_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!(0)));
        let x_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("x")));

        program.functions.push(FunctionInfo {
            name: "::hot::math/div".to_string(),
            namespace: "::hot::math".to_string(),
            arity: 2,
            is_variadic: false,
            param_names: vec!["a".to_string(), "b".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false, false],
            flow_type: None,
            instructions: vec![],
            register_count: 0,
            moves: Vec::new(),
            source: None,
        });

        program.functions.push(FunctionInfo {
            moves: Vec::new(),
            name: "::test/div_by_zero".to_string(),
            namespace: "::test".to_string(),
            arity: 1,
            is_variadic: false,
            param_names: vec!["x".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false],
            flow_type: None,
            instructions: vec![
                Instruction::LoadVar {
                    dest: 0,
                    var_name: x_name,
                },
                Instruction::LoadConst {
                    dest: 1,
                    constant: zero_const,
                },
                Instruction::CallUserFunction {
                    dest: 2,
                    function_id: 0, // ::hot::math/div
                    args_start: 0,
                    args_count: 2,
                },
                Instruction::Return { value: 2 },
            ],
            register_count: 3,
            source: None,
        });

        let conf = val!({"jit": {"mode": "enabled", "threshold": 1}});
        let mut vm = make_test_vm(program, conf);

        let result = vm.execute_compiled_user_function(1, &[val!(10)]).unwrap();
        assert!(
            result.is_err(),
            "div(10, 0) should return Result.Err, got {:?}",
            result
        );
    }

    #[test]
    fn jit_mixed_int_dec_arithmetic() {
        let mut program = BytecodeProgram::new();
        let dec_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(Val::Dec(
            D256::from_str("1.5", Context::default()).unwrap(),
        )));
        let x_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("x")));

        program.functions.push(FunctionInfo {
            moves: Vec::new(),
            name: "::test/add_mixed".to_string(),
            namespace: "::test".to_string(),
            arity: 1,
            is_variadic: false,
            param_names: vec!["x".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false],
            flow_type: None,
            instructions: vec![
                Instruction::LoadVar {
                    dest: 0,
                    var_name: x_name,
                },
                Instruction::LoadConst {
                    dest: 1,
                    constant: dec_const,
                },
                Instruction::Add {
                    dest: 2,
                    left: 0,
                    right: 1,
                },
                Instruction::Return { value: 2 },
            ],
            register_count: 3,
            source: None,
        });

        let sig = TypeSig::from_args(&[val!(10)]);
        let compiled = compile_supported_function(
            &program,
            0,
            &program.functions[0],
            &sig,
            CallNames::default(),
        )
        .unwrap();
        let result = compiled.call(&[val!(10)]).unwrap();
        let expected = Val::Dec(D256::from_str("11.5", Context::default()).unwrap());
        assert_eq!(
            result, expected,
            "Int(10) + Dec(1.5) should produce Dec(11.5)"
        );
    }

    #[test]
    fn jit_general_binop_non_numeric_falls_back_to_vm() {
        let mut program = BytecodeProgram::new();
        let null_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(Val::Null));
        let x_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("x")));

        program.functions.push(FunctionInfo {
            name: "::hot::math/add".to_string(),
            namespace: "::hot::math".to_string(),
            arity: 2,
            is_variadic: false,
            param_names: vec!["a".to_string(), "b".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false, false],
            flow_type: None,
            instructions: vec![],
            register_count: 0,
            moves: Vec::new(),
            source: None,
        });

        program.functions.push(FunctionInfo {
            moves: Vec::new(),
            name: "::test/add_null".to_string(),
            namespace: "::test".to_string(),
            arity: 1,
            is_variadic: false,
            param_names: vec!["x".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false],
            flow_type: None,
            instructions: vec![
                Instruction::LoadVar {
                    dest: 0,
                    var_name: x_name,
                },
                Instruction::LoadConst {
                    dest: 1,
                    constant: null_const,
                },
                Instruction::CallUserFunction {
                    dest: 2,
                    function_id: 0,
                    args_start: 0,
                    args_count: 2,
                },
                Instruction::Return { value: 2 },
            ],
            register_count: 3,
            source: None,
        });

        // Non-force mode: JIT should bail out gracefully and fall back to VM
        let conf = val!({"jit": {"mode": "enabled", "threshold": 1}});
        let mut vm = make_test_vm(program, conf);

        let result = vm.execute_compiled_user_function(1, &[val!("hello")]);
        assert!(
            result.is_ok(),
            "add(Str, Null) should fall back to VM, not panic; got {:?}",
            result
        );
        assert!(
            !vm.jit_has_compiled_function(1),
            "function should not be JIT-compiled"
        );
    }

    // --- KnownCoreCall tests ---

    #[test]
    fn jit_known_core_sub() {
        let mut program = BytecodeProgram::new();
        let three_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!(3)));
        let x_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("x")));

        program.functions.push(FunctionInfo {
            name: "::hot::math/sub".to_string(),
            namespace: "::hot::math".to_string(),
            arity: 2,
            is_variadic: false,
            param_names: vec!["a".to_string(), "b".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false, false],
            flow_type: None,
            instructions: vec![],
            register_count: 0,
            moves: Vec::new(),
            source: None,
        });

        program.functions.push(FunctionInfo {
            moves: Vec::new(),
            name: "::test/sub_test".to_string(),
            namespace: "::test".to_string(),
            arity: 1,
            is_variadic: false,
            param_names: vec!["x".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false],
            flow_type: None,
            instructions: vec![
                Instruction::LoadVar {
                    dest: 0,
                    var_name: x_name,
                },
                Instruction::LoadConst {
                    dest: 1,
                    constant: three_const,
                },
                Instruction::CallUserFunction {
                    dest: 2,
                    function_id: 0,
                    args_start: 0,
                    args_count: 2,
                },
                Instruction::Return { value: 2 },
            ],
            register_count: 3,
            source: None,
        });

        let conf = val!({"jit": {"mode": "enabled", "threshold": 1}});
        let mut vm = make_test_vm(program, conf);
        assert_eq!(
            vm.execute_compiled_user_function(1, &[val!(10)]).unwrap(),
            val!(7)
        );
    }

    #[test]
    fn jit_known_core_mul() {
        let mut program = BytecodeProgram::new();
        let seven_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!(7)));
        let x_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("x")));

        program.functions.push(FunctionInfo {
            name: "::hot::math/mul".to_string(),
            namespace: "::hot::math".to_string(),
            arity: 2,
            is_variadic: false,
            param_names: vec!["a".to_string(), "b".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false, false],
            flow_type: None,
            instructions: vec![],
            register_count: 0,
            moves: Vec::new(),
            source: None,
        });

        program.functions.push(FunctionInfo {
            moves: Vec::new(),
            name: "::test/mul_test".to_string(),
            namespace: "::test".to_string(),
            arity: 1,
            is_variadic: false,
            param_names: vec!["x".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false],
            flow_type: None,
            instructions: vec![
                Instruction::LoadVar {
                    dest: 0,
                    var_name: x_name,
                },
                Instruction::LoadConst {
                    dest: 1,
                    constant: seven_const,
                },
                Instruction::CallUserFunction {
                    dest: 2,
                    function_id: 0,
                    args_start: 0,
                    args_count: 2,
                },
                Instruction::Return { value: 2 },
            ],
            register_count: 3,
            source: None,
        });

        let conf = val!({"jit": {"mode": "enabled", "threshold": 1}});
        let mut vm = make_test_vm(program, conf);
        assert_eq!(
            vm.execute_compiled_user_function(1, &[val!(6)]).unwrap(),
            val!(42)
        );
    }

    #[test]
    fn jit_known_core_div() {
        let mut program = BytecodeProgram::new();
        let four_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!(4)));
        let x_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("x")));

        program.functions.push(FunctionInfo {
            name: "::hot::math/div".to_string(),
            namespace: "::hot::math".to_string(),
            arity: 2,
            is_variadic: false,
            param_names: vec!["a".to_string(), "b".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false, false],
            flow_type: None,
            instructions: vec![],
            register_count: 0,
            moves: Vec::new(),
            source: None,
        });

        program.functions.push(FunctionInfo {
            moves: Vec::new(),
            name: "::test/div_test".to_string(),
            namespace: "::test".to_string(),
            arity: 1,
            is_variadic: false,
            param_names: vec!["x".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false],
            flow_type: None,
            instructions: vec![
                Instruction::LoadVar {
                    dest: 0,
                    var_name: x_name,
                },
                Instruction::LoadConst {
                    dest: 1,
                    constant: four_const,
                },
                Instruction::CallUserFunction {
                    dest: 2,
                    function_id: 0,
                    args_start: 0,
                    args_count: 2,
                },
                Instruction::Return { value: 2 },
            ],
            register_count: 3,
            source: None,
        });

        let conf = val!({"jit": {"mode": "enabled", "threshold": 1}});
        let mut vm = make_test_vm(program, conf);
        let result = vm.execute_compiled_user_function(1, &[val!(10)]).unwrap();
        let expected = Val::Dec(D256::from_str("2.5", Context::default()).unwrap());
        assert_eq!(result, expected);
    }

    #[test]
    fn jit_known_core_mod() {
        let mut program = BytecodeProgram::new();
        let three_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!(3)));
        let x_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("x")));

        program.functions.push(FunctionInfo {
            name: "::hot::math/mod".to_string(),
            namespace: "::hot::math".to_string(),
            arity: 2,
            is_variadic: false,
            param_names: vec!["a".to_string(), "b".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false, false],
            flow_type: None,
            instructions: vec![],
            register_count: 0,
            moves: Vec::new(),
            source: None,
        });

        program.functions.push(FunctionInfo {
            moves: Vec::new(),
            name: "::test/mod_test".to_string(),
            namespace: "::test".to_string(),
            arity: 1,
            is_variadic: false,
            param_names: vec!["x".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false],
            flow_type: None,
            instructions: vec![
                Instruction::LoadVar {
                    dest: 0,
                    var_name: x_name,
                },
                Instruction::LoadConst {
                    dest: 1,
                    constant: three_const,
                },
                Instruction::CallUserFunction {
                    dest: 2,
                    function_id: 0,
                    args_start: 0,
                    args_count: 2,
                },
                Instruction::Return { value: 2 },
            ],
            register_count: 3,
            source: None,
        });

        let conf = val!({"jit": {"mode": "enabled", "threshold": 1}});
        let mut vm = make_test_vm(program, conf);
        assert_eq!(
            vm.execute_compiled_user_function(1, &[val!(10)]).unwrap(),
            val!(1)
        );
    }

    #[test]
    fn jit_known_core_eq() {
        let mut program = BytecodeProgram::new();
        let five_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!(5)));
        let x_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("x")));

        program.functions.push(FunctionInfo {
            name: "::hot::cmp/eq".to_string(),
            namespace: "::hot::cmp".to_string(),
            arity: 2,
            is_variadic: false,
            param_names: vec!["a".to_string(), "b".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false, false],
            flow_type: None,
            instructions: vec![],
            register_count: 0,
            moves: Vec::new(),
            source: None,
        });

        program.functions.push(FunctionInfo {
            moves: Vec::new(),
            name: "::test/eq_test".to_string(),
            namespace: "::test".to_string(),
            arity: 1,
            is_variadic: false,
            param_names: vec!["x".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false],
            flow_type: None,
            instructions: vec![
                Instruction::LoadVar {
                    dest: 0,
                    var_name: x_name,
                },
                Instruction::LoadConst {
                    dest: 1,
                    constant: five_const,
                },
                Instruction::CallUserFunction {
                    dest: 2,
                    function_id: 0,
                    args_start: 0,
                    args_count: 2,
                },
                Instruction::Return { value: 2 },
            ],
            register_count: 3,
            source: None,
        });

        let conf = val!({"jit": {"mode": "enabled", "threshold": 1}});
        let mut vm = make_test_vm(program, conf);
        assert_eq!(
            vm.execute_compiled_user_function(1, &[val!(5)]).unwrap(),
            val!(true)
        );
    }

    #[test]
    fn jit_known_core_ne() {
        let mut program = BytecodeProgram::new();
        let three_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!(3)));
        let x_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("x")));

        program.functions.push(FunctionInfo {
            name: "::hot::cmp/ne".to_string(),
            namespace: "::hot::cmp".to_string(),
            arity: 2,
            is_variadic: false,
            param_names: vec!["a".to_string(), "b".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false, false],
            flow_type: None,
            instructions: vec![],
            register_count: 0,
            moves: Vec::new(),
            source: None,
        });

        program.functions.push(FunctionInfo {
            moves: Vec::new(),
            name: "::test/ne_test".to_string(),
            namespace: "::test".to_string(),
            arity: 1,
            is_variadic: false,
            param_names: vec!["x".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false],
            flow_type: None,
            instructions: vec![
                Instruction::LoadVar {
                    dest: 0,
                    var_name: x_name,
                },
                Instruction::LoadConst {
                    dest: 1,
                    constant: three_const,
                },
                Instruction::CallUserFunction {
                    dest: 2,
                    function_id: 0,
                    args_start: 0,
                    args_count: 2,
                },
                Instruction::Return { value: 2 },
            ],
            register_count: 3,
            source: None,
        });

        let conf = val!({"jit": {"mode": "enabled", "threshold": 1}});
        let mut vm = make_test_vm(program, conf);
        assert_eq!(
            vm.execute_compiled_user_function(1, &[val!(5)]).unwrap(),
            val!(true)
        );
    }

    #[test]
    fn jit_known_core_gt() {
        let mut program = BytecodeProgram::new();
        let three_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!(3)));
        let x_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("x")));

        program.functions.push(FunctionInfo {
            name: "::hot::cmp/gt".to_string(),
            namespace: "::hot::cmp".to_string(),
            arity: 2,
            is_variadic: false,
            param_names: vec!["a".to_string(), "b".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false, false],
            flow_type: None,
            instructions: vec![],
            register_count: 0,
            moves: Vec::new(),
            source: None,
        });

        program.functions.push(FunctionInfo {
            moves: Vec::new(),
            name: "::test/gt_test".to_string(),
            namespace: "::test".to_string(),
            arity: 1,
            is_variadic: false,
            param_names: vec!["x".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false],
            flow_type: None,
            instructions: vec![
                Instruction::LoadVar {
                    dest: 0,
                    var_name: x_name,
                },
                Instruction::LoadConst {
                    dest: 1,
                    constant: three_const,
                },
                Instruction::CallUserFunction {
                    dest: 2,
                    function_id: 0,
                    args_start: 0,
                    args_count: 2,
                },
                Instruction::Return { value: 2 },
            ],
            register_count: 3,
            source: None,
        });

        let conf = val!({"jit": {"mode": "enabled", "threshold": 1}});
        let mut vm = make_test_vm(program, conf);
        assert_eq!(
            vm.execute_compiled_user_function(1, &[val!(5)]).unwrap(),
            val!(true)
        );
    }

    #[test]
    fn jit_known_core_gte() {
        let mut program = BytecodeProgram::new();
        let five_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!(5)));
        let x_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("x")));

        program.functions.push(FunctionInfo {
            name: "::hot::cmp/gte".to_string(),
            namespace: "::hot::cmp".to_string(),
            arity: 2,
            is_variadic: false,
            param_names: vec!["a".to_string(), "b".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false, false],
            flow_type: None,
            instructions: vec![],
            register_count: 0,
            moves: Vec::new(),
            source: None,
        });

        program.functions.push(FunctionInfo {
            moves: Vec::new(),
            name: "::test/gte_test".to_string(),
            namespace: "::test".to_string(),
            arity: 1,
            is_variadic: false,
            param_names: vec!["x".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false],
            flow_type: None,
            instructions: vec![
                Instruction::LoadVar {
                    dest: 0,
                    var_name: x_name,
                },
                Instruction::LoadConst {
                    dest: 1,
                    constant: five_const,
                },
                Instruction::CallUserFunction {
                    dest: 2,
                    function_id: 0,
                    args_start: 0,
                    args_count: 2,
                },
                Instruction::Return { value: 2 },
            ],
            register_count: 3,
            source: None,
        });

        let conf = val!({"jit": {"mode": "enabled", "threshold": 1}});
        let mut vm = make_test_vm(program, conf);
        assert_eq!(
            vm.execute_compiled_user_function(1, &[val!(5)]).unwrap(),
            val!(true)
        );
    }

    #[test]
    fn jit_known_core_lt() {
        let mut program = BytecodeProgram::new();
        let five_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!(5)));
        let x_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("x")));

        program.functions.push(FunctionInfo {
            name: "::hot::cmp/lt".to_string(),
            namespace: "::hot::cmp".to_string(),
            arity: 2,
            is_variadic: false,
            param_names: vec!["a".to_string(), "b".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false, false],
            flow_type: None,
            instructions: vec![],
            register_count: 0,
            moves: Vec::new(),
            source: None,
        });

        program.functions.push(FunctionInfo {
            moves: Vec::new(),
            name: "::test/lt_test".to_string(),
            namespace: "::test".to_string(),
            arity: 1,
            is_variadic: false,
            param_names: vec!["x".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false],
            flow_type: None,
            instructions: vec![
                Instruction::LoadVar {
                    dest: 0,
                    var_name: x_name,
                },
                Instruction::LoadConst {
                    dest: 1,
                    constant: five_const,
                },
                Instruction::CallUserFunction {
                    dest: 2,
                    function_id: 0,
                    args_start: 0,
                    args_count: 2,
                },
                Instruction::Return { value: 2 },
            ],
            register_count: 3,
            source: None,
        });

        let conf = val!({"jit": {"mode": "enabled", "threshold": 1}});
        let mut vm = make_test_vm(program, conf);
        assert_eq!(
            vm.execute_compiled_user_function(1, &[val!(3)]).unwrap(),
            val!(true)
        );
    }

    #[test]
    fn jit_known_core_lte() {
        let mut program = BytecodeProgram::new();
        let five_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!(5)));
        let x_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("x")));

        program.functions.push(FunctionInfo {
            name: "::hot::cmp/lte".to_string(),
            namespace: "::hot::cmp".to_string(),
            arity: 2,
            is_variadic: false,
            param_names: vec!["a".to_string(), "b".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false, false],
            flow_type: None,
            instructions: vec![],
            register_count: 0,
            moves: Vec::new(),
            source: None,
        });

        program.functions.push(FunctionInfo {
            moves: Vec::new(),
            name: "::test/lte_test".to_string(),
            namespace: "::test".to_string(),
            arity: 1,
            is_variadic: false,
            param_names: vec!["x".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false],
            flow_type: None,
            instructions: vec![
                Instruction::LoadVar {
                    dest: 0,
                    var_name: x_name,
                },
                Instruction::LoadConst {
                    dest: 1,
                    constant: five_const,
                },
                Instruction::CallUserFunction {
                    dest: 2,
                    function_id: 0,
                    args_start: 0,
                    args_count: 2,
                },
                Instruction::Return { value: 2 },
            ],
            register_count: 3,
            source: None,
        });

        let conf = val!({"jit": {"mode": "enabled", "threshold": 1}});
        let mut vm = make_test_vm(program, conf);
        assert_eq!(
            vm.execute_compiled_user_function(1, &[val!(5)]).unwrap(),
            val!(true)
        );
    }

    #[test]
    fn jit_known_core_not() {
        let mut program = BytecodeProgram::new();
        let x_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("x")));

        program.functions.push(FunctionInfo {
            name: "::hot::bool/not".to_string(),
            namespace: "::hot::bool".to_string(),
            arity: 1,
            is_variadic: false,
            param_names: vec!["x".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false],
            flow_type: None,
            instructions: vec![],
            register_count: 0,
            moves: Vec::new(),
            source: None,
        });

        program.functions.push(FunctionInfo {
            moves: Vec::new(),
            name: "::test/not_test".to_string(),
            namespace: "::test".to_string(),
            arity: 1,
            is_variadic: false,
            param_names: vec!["x".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false],
            flow_type: None,
            instructions: vec![
                Instruction::LoadVar {
                    dest: 0,
                    var_name: x_name,
                },
                Instruction::CallUserFunction {
                    dest: 1,
                    function_id: 0,
                    args_start: 0,
                    args_count: 1,
                },
                Instruction::Return { value: 1 },
            ],
            register_count: 2,
            source: None,
        });

        let conf = val!({"jit": {"mode": "enabled", "threshold": 1}});
        let mut vm = make_test_vm(program, conf);
        assert_eq!(
            vm.execute_compiled_user_function(1, &[val!(false)])
                .unwrap(),
            val!(true)
        );
    }

    #[test]
    fn jit_known_core_is_zero() {
        let mut program = BytecodeProgram::new();
        let x_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("x")));

        program.functions.push(FunctionInfo {
            name: "::hot::math/is-zero".to_string(),
            namespace: "::hot::math".to_string(),
            arity: 1,
            is_variadic: false,
            param_names: vec!["x".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false],
            flow_type: None,
            instructions: vec![],
            register_count: 0,
            moves: Vec::new(),
            source: None,
        });

        program.functions.push(FunctionInfo {
            moves: Vec::new(),
            name: "::test/is_zero_test".to_string(),
            namespace: "::test".to_string(),
            arity: 1,
            is_variadic: false,
            param_names: vec!["x".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false],
            flow_type: None,
            instructions: vec![
                Instruction::LoadVar {
                    dest: 0,
                    var_name: x_name,
                },
                Instruction::CallUserFunction {
                    dest: 1,
                    function_id: 0,
                    args_start: 0,
                    args_count: 1,
                },
                Instruction::Return { value: 1 },
            ],
            register_count: 2,
            source: None,
        });

        let conf = val!({"jit": {"mode": "enabled", "threshold": 1}});
        let mut vm = make_test_vm(program, conf);
        assert_eq!(
            vm.execute_compiled_user_function(1, &[val!(0)]).unwrap(),
            val!(true)
        );
    }

    #[test]
    fn jit_map_keys_refuse_values_past_the_shape_budget() {
        let map = Val::map(ValIndexMap::default());
        let depth = crate::lang::runtime::limits::MAX_VALUE_DEPTH + 10;
        let key = (0..depth).fold(Val::Null, |value, _| Val::vec(vec![value]));
        let value = Val::Int(1);
        let output = unsafe {
            super::hot_jit_set_element(
                super::new_owned_val(map),
                (&key as *const Val) as i64,
                (&value as *const Val) as i64,
            )
        };
        let output = unsafe { super::take_owned_val(output) };
        assert!(output.is_err());
        assert!(output.to_string().contains("nesting depth"));
    }

    // --- DotAccess, MakeVec, MergeMaps, SetElement, VecAppend tests ---

    #[test]
    fn jit_dot_access_on_map() {
        let mut program = BytecodeProgram::new();
        let m_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("m")));
        let x_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("x")));

        program.functions.push(FunctionInfo {
            moves: Vec::new(),
            name: "::test/dot_access".to_string(),
            namespace: "::test".to_string(),
            arity: 1,
            is_variadic: false,
            param_names: vec!["m".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false],
            flow_type: None,
            instructions: vec![
                Instruction::LoadVar {
                    dest: 0,
                    var_name: m_name,
                },
                Instruction::DotAccess {
                    dest: 1,
                    object: 0,
                    property: x_const,
                },
                Instruction::Return { value: 1 },
            ],
            register_count: 2,
            source: None,
        });

        let conf = val!({"jit": {"mode": "enabled", "threshold": 1}});
        let mut vm = make_test_vm(program, conf);
        let result = vm
            .execute_compiled_user_function(0, &[val!({"x": 42})])
            .unwrap();
        assert_eq!(result, val!(42));
    }

    #[test]
    fn jit_make_vec() {
        let mut program = BytecodeProgram::new();
        let a_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("a")));
        let b_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("b")));

        program.functions.push(FunctionInfo {
            moves: Vec::new(),
            name: "::test/make_vec".to_string(),
            namespace: "::test".to_string(),
            arity: 2,
            is_variadic: false,
            param_names: vec!["a".to_string(), "b".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false, false],
            flow_type: None,
            instructions: vec![
                Instruction::LoadVar {
                    dest: 0,
                    var_name: a_name,
                },
                Instruction::LoadVar {
                    dest: 1,
                    var_name: b_name,
                },
                Instruction::MakeVec {
                    dest: 2,
                    elements_start: 0,
                    count: 2,
                },
                Instruction::Return { value: 2 },
            ],
            register_count: 3,
            source: None,
        });

        let conf = val!({"jit": {"mode": "enabled", "threshold": 1}});
        let mut vm = make_test_vm(program, conf);
        let result = vm
            .execute_compiled_user_function(0, &[val!(1), val!(2)])
            .unwrap();
        assert_eq!(result, val!([1, 2]));
    }

    #[test]
    fn jit_merge_maps() {
        let mut vm = merge_maps_vm();
        let a = val!({"x": 1});
        let b = val!({"y": 2});
        let result = vm.execute_compiled_user_function(0, &[a, b]).unwrap();
        assert_eq!(result, val!({"x": 1, "y": 2}));
    }

    #[test]
    fn jit_merge_maps_spreads_typed_fields() {
        let mut vm = merge_maps_vm();
        let a = val!({"tls": true});
        let b = val!({"$type": "::test/Server", "$val": {"host": "a.example", "port": 1}});
        let result = vm.execute_compiled_user_function(0, &[a, b]).unwrap();
        assert_eq!(result, val!({"tls": true, "host": "a.example", "port": 1}));
    }

    /// `a` and `b` merged with `MergeMaps`, JIT-compiled on first call.
    fn merge_maps_vm() -> VirtualMachine {
        let mut program = BytecodeProgram::new();
        let a_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("a")));
        let b_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("b")));

        program.functions.push(FunctionInfo {
            moves: Vec::new(),
            name: "::test/merge_maps".to_string(),
            namespace: "::test".to_string(),
            arity: 2,
            is_variadic: false,
            param_names: vec!["a".to_string(), "b".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false, false],
            flow_type: None,
            instructions: vec![
                Instruction::LoadVar {
                    dest: 0,
                    var_name: a_name,
                },
                Instruction::LoadVar {
                    dest: 1,
                    var_name: b_name,
                },
                Instruction::MergeMaps { dest: 0, source: 1 },
                Instruction::Return { value: 0 },
            ],
            register_count: 2,
            source: None,
        });

        let conf = val!({"jit": {"mode": "enabled", "threshold": 1}});
        make_test_vm(program, conf)
    }

    #[test]
    fn jit_set_element_on_map() {
        let mut program = BytecodeProgram::new();
        let m_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("m")));
        let key_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("key")));
        let val_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!(99)));

        program.functions.push(FunctionInfo {
            moves: Vec::new(),
            name: "::test/set_element".to_string(),
            namespace: "::test".to_string(),
            arity: 1,
            is_variadic: false,
            param_names: vec!["m".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false],
            flow_type: None,
            instructions: vec![
                Instruction::LoadVar {
                    dest: 0,
                    var_name: m_name,
                },
                Instruction::LoadConst {
                    dest: 1,
                    constant: key_const,
                },
                Instruction::LoadConst {
                    dest: 2,
                    constant: val_const,
                },
                Instruction::SetElement {
                    collection: 0,
                    index: 1,
                    value: 2,
                },
                Instruction::Return { value: 0 },
            ],
            register_count: 3,
            source: None,
        });

        let conf = val!({"jit": {"mode": "enabled", "threshold": 1}});
        let mut vm = make_test_vm(program, conf);
        let result = vm.execute_compiled_user_function(0, &[val!({})]).unwrap();
        assert_eq!(result, val!({"key": 99}));
    }

    #[test]
    fn jit_vec_append() {
        let mut program = BytecodeProgram::new();
        let v_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("v")));
        let val_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!(42)));

        program.functions.push(FunctionInfo {
            moves: Vec::new(),
            name: "::test/vec_append".to_string(),
            namespace: "::test".to_string(),
            arity: 1,
            is_variadic: false,
            param_names: vec!["v".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false],
            flow_type: None,
            instructions: vec![
                Instruction::LoadVar {
                    dest: 0,
                    var_name: v_name,
                },
                Instruction::LoadConst {
                    dest: 1,
                    constant: val_const,
                },
                Instruction::VecAppend { vec: 0, value: 1 },
                Instruction::Return { value: 0 },
            ],
            register_count: 2,
            source: None,
        });

        let conf = val!({"jit": {"mode": "enabled", "threshold": 1}});
        let mut vm = make_test_vm(program, conf);
        let result = vm
            .execute_compiled_user_function(0, &[val!([1, 2])])
            .unwrap();
        assert_eq!(result, val!([1, 2, 42]));
    }

    // --- Error propagation tests ---

    #[test]
    fn jit_wrap_ok_and_ensure_result() {
        // Function: fn(x) { WrapOk(x) then EnsureResult }
        let mut program = BytecodeProgram::new();
        let x_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("x")));

        program.functions.push(FunctionInfo {
            moves: Vec::new(),
            name: "::test/wrap-ok".to_string(),
            namespace: "::test".to_string(),
            arity: 1,
            is_variadic: false,
            param_names: vec!["x".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false],
            flow_type: None,
            instructions: vec![
                Instruction::LoadVar {
                    dest: 0,
                    var_name: x_name,
                },
                Instruction::WrapOk { dest: 1, src: 0 },
                Instruction::EnsureResult { dest: 2, value: 1 },
                Instruction::Return { value: 2 },
            ],
            register_count: 3,
            source: None,
        });

        let conf = val!({"jit": {"mode": "enabled", "threshold": 1}});
        let mut vm = make_test_vm(program, conf);
        let result = vm.execute_compiled_user_function(0, &[val!(42)]).unwrap();
        // WrapOk wraps into an Ok result; EnsureResult should pass it through
        // The exact shape depends on VM semantics; verify it doesn't crash
        assert!(
            result != Val::Null,
            "WrapOk + EnsureResult should produce a non-null result"
        );
    }

    #[test]
    fn jit_begin_end_error_capture() {
        // Function that uses BeginErrorCapture / EndErrorCapture around a simple op
        let mut program = BytecodeProgram::new();
        let x_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("x")));

        program.functions.push(FunctionInfo {
            moves: Vec::new(),
            name: "::test/capture-error".to_string(),
            namespace: "::test".to_string(),
            arity: 1,
            is_variadic: false,
            param_names: vec!["x".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false],
            flow_type: None,
            instructions: vec![
                Instruction::BeginErrorCapture,
                Instruction::LoadVar {
                    dest: 0,
                    var_name: x_name,
                },
                Instruction::EndErrorCapture,
                Instruction::Return { value: 0 },
            ],
            register_count: 1,
            source: None,
        });

        let conf = val!({"jit": {"mode": "enabled", "threshold": 1}});
        let mut vm = make_test_vm(program, conf);
        let result = vm.execute_compiled_user_function(0, &[val!(99)]).unwrap();
        assert_eq!(result, val!(99));
    }

    // --- TemplateInterpolate test ---

    #[test]
    fn jit_template_interpolate() {
        // Function: fn(name) { `Hello, ${name}!` }
        let mut program = BytecodeProgram::new();
        let name_var = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("name")));
        let hello_part = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("Hello, ")));
        let excl_part = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("!")));

        program.functions.push(FunctionInfo {
            moves: Vec::new(),
            name: "::test/greet".to_string(),
            namespace: "::test".to_string(),
            arity: 1,
            is_variadic: false,
            param_names: vec!["name".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false],
            flow_type: None,
            instructions: vec![
                Instruction::LoadConst {
                    dest: 0,
                    constant: hello_part,
                },
                Instruction::LoadVar {
                    dest: 1,
                    var_name: name_var,
                },
                Instruction::LoadConst {
                    dest: 2,
                    constant: excl_part,
                },
                Instruction::TemplateInterpolate {
                    dest: 3,
                    parts_start: 0,
                    parts_count: 3,
                },
                Instruction::Return { value: 3 },
            ],
            register_count: 4,
            source: None,
        });

        let conf = val!({"jit": {"mode": "enabled", "threshold": 1}});
        let mut vm = make_test_vm(program, conf);
        let result = vm
            .execute_compiled_user_function(0, &[val!("World")])
            .unwrap();
        assert_eq!(result, val!("Hello, World!"));

        let null_result = vm.execute_compiled_user_function(0, &[Val::Null]).unwrap();
        assert_eq!(null_result, val!("Hello, !"));
    }

    // --- DynamicDotAccess test ---

    #[test]
    fn jit_dynamic_dot_access() {
        // Function: fn(m, key) { m[key] } using DynamicDotAccess
        let mut program = BytecodeProgram::new();
        let m_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("m")));
        let key_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("key")));

        program.functions.push(FunctionInfo {
            moves: Vec::new(),
            name: "::test/dyn-access".to_string(),
            namespace: "::test".to_string(),
            arity: 2,
            is_variadic: false,
            param_names: vec!["m".to_string(), "key".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false, false],
            flow_type: None,
            instructions: vec![
                Instruction::LoadVar {
                    dest: 0,
                    var_name: m_name,
                },
                Instruction::LoadVar {
                    dest: 1,
                    var_name: key_name,
                },
                Instruction::DynamicDotAccess {
                    dest: 2,
                    object: 0,
                    property: 1,
                },
                Instruction::Return { value: 2 },
            ],
            register_count: 3,
            source: None,
        });

        let conf = val!({"jit": {"mode": "enabled", "threshold": 1}});
        let mut vm = make_test_vm(program, conf);
        let result = vm
            .execute_compiled_user_function(0, &[val!({"x": 7, "y": 8}), val!("y")])
            .unwrap();
        assert_eq!(result, val!(8));
    }

    #[test]
    fn jit_and_interpreter_halt_on_property_access_errors() {
        let mut program = BytecodeProgram::new();
        let object_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("object")));
        let missing_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("Missing")));
        program.functions.push(FunctionInfo {
            moves: Vec::new(),
            name: "::test/missing-variant".to_string(),
            namespace: "::test".to_string(),
            arity: 1,
            is_variadic: false,
            param_names: vec!["object".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false],
            flow_type: None,
            instructions: vec![
                Instruction::LoadVar {
                    dest: 0,
                    var_name: object_name,
                },
                Instruction::DotAccess {
                    dest: 1,
                    object: 0,
                    property: missing_name,
                },
                Instruction::Return { value: 1 },
            ],
            register_count: 2,
            source: None,
        });
        let type_ref = Val::Box(Box::new(crate::lang::refs::TypeRef::new(
            "::test/Choice".to_string(),
            IndexMap::new(),
        )));
        let args = [type_ref];
        let mut interpreter = make_test_vm(
            program.clone(),
            val!({"jit": {"mode": "disabled", "threshold": 1}}),
        );
        let mut jitted = make_test_vm(program, val!({"jit": {"mode": "enabled", "threshold": 1}}));

        let interpreter_error = interpreter
            .execute_compiled_user_function(0, &args)
            .expect_err("interpreter access must halt")
            .to_string();
        let jit_error = jitted
            .execute_compiled_user_function(0, &args)
            .expect_err("JIT access must halt")
            .to_string();
        assert!(interpreter_error.contains("does not have variant"));
        assert!(jit_error.contains("does not have variant"));
        assert!(jitted.jit_has_compiled_function(0));
    }

    // --- DotSet test ---

    #[test]
    fn jit_dot_set() {
        // Function: fn(m) { m.x = 99; m }
        // DotSet mutates the object register in-place (no separate dest)
        let mut program = BytecodeProgram::new();
        let m_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("m")));
        let prop_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("x")));
        let val_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!(99)));

        program.functions.push(FunctionInfo {
            moves: Vec::new(),
            name: "::test/dot-set".to_string(),
            namespace: "::test".to_string(),
            arity: 1,
            is_variadic: false,
            param_names: vec!["m".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false],
            flow_type: None,
            instructions: vec![
                Instruction::LoadVar {
                    dest: 0,
                    var_name: m_name,
                },
                Instruction::LoadConst {
                    dest: 1,
                    constant: val_const,
                },
                Instruction::DotSet {
                    object: 0,
                    property: prop_name,
                    value: 1,
                    back: false,
                },
                Instruction::Return { value: 0 },
            ],
            register_count: 2,
            source: None,
        });

        let conf = val!({"jit": {"mode": "enabled", "threshold": 1}});
        let mut vm = make_test_vm(program, conf);
        for _ in 0..3 {
            let result = vm
                .execute_compiled_user_function(0, &[val!({"x": 1})])
                .unwrap();
            assert_eq!(result, val!({"x": 99}));
        }
    }

    #[test]
    fn jit_set_helpers_do_not_release_compile_time_owned_objects() {
        for dynamic in [false, true] {
            let program = constant_object_set_program(dynamic);
            let conf = val!({"jit": {"mode": "enabled", "threshold": 1}});
            let mut vm = make_test_vm(program, conf);

            for value in 0..32 {
                let result = vm
                    .execute_compiled_user_function(0, &[Val::Int(value)])
                    .unwrap_or_else(|error| panic!("dynamic={dynamic}, value={value}: {error}"));
                assert_eq!(result, val!({"a": value}));
            }
            assert!(vm.jit_has_compiled_function(0));
        }
    }

    #[test]
    fn jit_and_interpreter_load_deep_path_defaults_from_constants() {
        let mut program = BytecodeProgram::new();
        let object_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("object")));
        let property = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("child")));
        let default_value = program.constants.len() as u32;
        program
            .constants
            .push(Constant::Val(val!({"created": true})));
        program.functions.push(FunctionInfo {
            moves: Vec::new(),
            name: "::test/deep-path-default".to_string(),
            namespace: "::test".to_string(),
            arity: 1,
            is_variadic: false,
            param_names: vec!["object".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false],
            flow_type: None,
            instructions: vec![
                Instruction::LoadVar {
                    dest: 0,
                    var_name: object_name,
                },
                Instruction::DotAccessOrDefault {
                    dest: 1,
                    object: 0,
                    property,
                    default_value,
                },
                Instruction::Return { value: 1 },
            ],
            register_count: 2,
            source: None,
        });

        let mut interpreter = make_test_vm(
            program.clone(),
            val!({"jit": {"mode": "disabled", "threshold": 1}}),
        );
        let mut jitted = make_test_vm(program, val!({"jit": {"mode": "enabled", "threshold": 1}}));
        let expected = val!({"created": true});
        assert_eq!(
            interpreter
                .execute_compiled_user_function(0, &[Val::Null])
                .unwrap(),
            expected
        );
        assert_eq!(
            jitted
                .execute_compiled_user_function(0, &[Val::Null])
                .unwrap(),
            expected
        );
        assert!(jitted.jit_has_compiled_function(0));
    }

    #[test]
    fn jit_and_interpreter_grow_static_vector_assignment_identically() {
        let program = static_dot_set_program("5");
        let args = [val!([10, 20]), val!(99)];
        let mut interpreter = make_test_vm(
            program.clone(),
            val!({"jit": {"mode": "disabled", "threshold": 1}}),
        );
        let mut jitted = make_test_vm(program, val!({"jit": {"mode": "enabled", "threshold": 1}}));

        let expected = val!([10, 20, null, null, null, 99]);
        assert_eq!(
            interpreter
                .execute_compiled_user_function(0, &args)
                .unwrap(),
            expected
        );
        assert_eq!(
            jitted.execute_compiled_user_function(0, &args).unwrap(),
            expected
        );
        assert!(jitted.jit_has_compiled_function(0));
    }

    #[test]
    fn jit_and_interpreter_halt_on_invalid_static_assignment() {
        let program = static_dot_set_program("field");
        let args = [val!(7), val!(99)];
        let mut interpreter = make_test_vm(
            program.clone(),
            val!({"jit": {"mode": "disabled", "threshold": 1}}),
        );
        let mut jitted = make_test_vm(program, val!({"jit": {"mode": "enabled", "threshold": 1}}));

        let interpreter_error = interpreter
            .execute_compiled_user_function(0, &args)
            .expect_err("interpreter assignment must halt")
            .to_string();
        let jit_error = jitted
            .execute_compiled_user_function(0, &args)
            .expect_err("JIT assignment must halt")
            .to_string();
        assert!(interpreter_error.contains("Cannot set property"));
        assert!(jit_error.contains("Cannot set property"));
        assert!(jitted.jit_has_compiled_function(0));
    }

    #[test]
    fn jit_and_interpreter_halt_on_invalid_dynamic_vector_keys() {
        for key in [val!(-1), val!("not-an-index")] {
            let program = dynamic_dot_set_program();
            let args = [val!([10, 20]), key, val!(99)];
            let mut interpreter = make_test_vm(
                program.clone(),
                val!({"jit": {"mode": "disabled", "threshold": 1}}),
            );
            let mut jitted =
                make_test_vm(program, val!({"jit": {"mode": "enabled", "threshold": 1}}));

            assert!(
                interpreter
                    .execute_compiled_user_function(0, &args)
                    .is_err()
            );
            assert!(jitted.execute_compiled_user_function(0, &args).is_err());
            assert!(jitted.jit_has_compiled_function(0));
        }
    }

    #[test]
    fn jit_and_interpreter_enforce_dynamic_vector_collection_limit() {
        let program = dynamic_dot_set_program();
        let too_large = crate::lang::runtime::limits::DEFAULT_MAX_COLLECTION_SIZE as i64;
        let args = [val!([1]), Val::Int(too_large), val!(99)];
        let mut interpreter = make_test_vm(
            program.clone(),
            val!({"jit": {"mode": "disabled", "threshold": 1}}),
        );
        let mut jitted = make_test_vm(program, val!({"jit": {"mode": "enabled", "threshold": 1}}));

        let interpreter_error = interpreter
            .execute_compiled_user_function(0, &args)
            .expect_err("interpreter must enforce collection limit")
            .to_string();
        let jit_error = jitted
            .execute_compiled_user_function(0, &args)
            .expect_err("JIT must enforce collection limit")
            .to_string();
        assert!(interpreter_error.contains("limit"));
        assert!(jit_error.contains("limit"));
        assert!(jitted.jit_has_compiled_function(0));
    }

    #[test]
    fn jit_and_interpreter_route_non_string_keys_through_tagged_payloads() {
        let mut payload = ValIndexMap::default();
        payload.insert(val!(0), val!("old"));
        let mut wrapper = ValIndexMap::default();
        wrapper.insert(Val::from("$type"), Val::from("::test/Tagged"));
        wrapper.insert(Val::from("$val"), Val::map(payload));
        let args = [Val::map(wrapper), val!(0), val!("new")];
        let program = dynamic_dot_set_program();
        let mut interpreter = make_test_vm(
            program.clone(),
            val!({"jit": {"mode": "disabled", "threshold": 1}}),
        );
        let mut jitted = make_test_vm(program, val!({"jit": {"mode": "enabled", "threshold": 1}}));

        let interpreted = interpreter
            .execute_compiled_user_function(0, &args)
            .unwrap();
        let compiled = jitted.execute_compiled_user_function(0, &args).unwrap();
        assert_eq!(compiled, interpreted);
        assert_eq!(compiled.unwrap_ok(), None);
        let Val::Map(outer) = compiled else {
            panic!("tagged result must remain a map")
        };
        assert!(
            !outer.contains_key(&val!(0)),
            "key must not leak beside tag"
        );
        let Some(Val::Map(payload)) = outer.get(&Val::from("$val")) else {
            panic!("tagged payload must remain a map")
        };
        assert_eq!(payload.get(&val!(0)), Some(&val!("new")));
        assert!(jitted.jit_has_compiled_function(0));
    }

    #[test]
    fn jit_and_interpreter_preserve_reserved_tagged_metadata() {
        let mut payload = ValIndexMap::default();
        payload.insert(Val::from("message"), Val::from("original"));
        let mut wrapper = ValIndexMap::default();
        wrapper.insert(Val::from("$type"), Val::from("::hot::run/Failure"));
        wrapper.insert(Val::from("$origin"), val!({"name": "test"}));
        wrapper.insert(Val::from("$val"), Val::map(payload));
        let args = [Val::map(wrapper), val!("rewritten")];
        let program = static_dot_set_program("message");
        let mut interpreter = make_test_vm(
            program.clone(),
            val!({"jit": {"mode": "disabled", "threshold": 1}}),
        );
        let mut jitted = make_test_vm(program, val!({"jit": {"mode": "enabled", "threshold": 1}}));

        let interpreted = interpreter
            .execute_compiled_user_function(0, &args)
            .unwrap();
        let compiled = jitted.execute_compiled_user_function(0, &args).unwrap();
        assert_eq!(compiled, interpreted);
        let Val::Map(outer) = compiled else {
            panic!("tagged result must remain a map")
        };
        assert_eq!(
            outer.get(&Val::from("$origin")),
            Some(&val!({"name": "test"}))
        );
        let Some(Val::Map(payload)) = outer.get(&Val::from("$val")) else {
            panic!("tagged payload must remain a map")
        };
        assert_eq!(payload.get(&Val::from("message")), Some(&val!("rewritten")));
        assert!(jitted.jit_has_compiled_function(0));
    }

    #[test]
    fn jit_and_interpreter_halt_before_rewriting_result_err_payload() {
        let program = static_dot_set_program("message");
        let args = [Val::err(val!({"message": "original"})), val!("rewritten")];
        let mut interpreter = make_test_vm(
            program.clone(),
            val!({"jit": {"mode": "disabled", "threshold": 1}}),
        );
        let mut jitted = make_test_vm(program, val!({"jit": {"mode": "enabled", "threshold": 1}}));

        let interpreter_error = interpreter
            .execute_compiled_user_function(0, &args)
            .expect_err("interpreter must propagate Result.Err")
            .to_string();
        let jit_error = jitted
            .execute_compiled_user_function(0, &args)
            .expect_err("JIT must propagate Result.Err")
            .to_string();
        assert!(interpreter_error.contains("original"));
        assert!(jit_error.contains("original"));
        assert!(!interpreter_error.contains("rewritten"));
        assert!(!jit_error.contains("rewritten"));
        assert_eq!(jit_error, interpreter_error);
        assert!(jitted.jit_has_compiled_function(0));
    }

    // --- StoreGlobal test ---

    #[test]
    fn jit_store_global() {
        let mut program = BytecodeProgram::new();
        let ns_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("::test")));
        let var_name_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("my-var")));
        let val_const = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!(42)));

        program.functions.push(FunctionInfo {
            moves: Vec::new(),
            name: "::test/store-and-return".to_string(),
            namespace: "::test".to_string(),
            arity: 0,
            is_variadic: false,
            param_names: vec![],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![],
            flow_type: None,
            instructions: vec![
                Instruction::LoadConst {
                    dest: 0,
                    constant: val_const,
                },
                Instruction::StoreGlobal {
                    namespace: ns_const,
                    var_name: var_name_const,
                    value: 0,
                },
                Instruction::Return { value: 0 },
            ],
            register_count: 1,
            source: None,
        });

        let conf = val!({"jit": {"mode": "enabled", "threshold": 1}});
        let mut vm = make_test_vm(program, conf);
        let result = vm.execute_compiled_user_function(0, &[]).unwrap();
        assert_eq!(result, val!(42));
    }

    // --- ExtractInnerVal test ---

    #[test]
    fn jit_extract_inner_val() {
        let mut program = BytecodeProgram::new();
        let x_name = program.constants.len() as u32;
        program.constants.push(Constant::Val(val!("x")));

        program.functions.push(FunctionInfo {
            moves: Vec::new(),
            name: "::test/extract-inner".to_string(),
            namespace: "::test".to_string(),
            arity: 1,
            is_variadic: false,
            param_names: vec!["x".to_string()],
            param_types: vec![],
            return_type: 0,
            lazy_params: vec![false],
            flow_type: None,
            instructions: vec![
                Instruction::LoadVar {
                    dest: 0,
                    var_name: x_name,
                },
                Instruction::ExtractInnerVal { dest: 1, src: 0 },
                Instruction::Return { value: 1 },
            ],
            register_count: 2,
            source: None,
        });

        let conf = val!({"jit": {"mode": "enabled", "threshold": 1}});
        let mut vm = make_test_vm(program, conf);
        // ExtractInnerVal on a plain value should pass it through
        let result = vm.execute_compiled_user_function(0, &[val!(42)]).unwrap();
        assert_eq!(result, val!(42));
    }

    // --- Source-level parity: the interpreter and code compiled at once ---

    /// `source` compiled and its namespaces initialized, with `jit` as the
    /// VM's JIT config.
    fn source_vm(source: &str, jit: Val) -> VirtualMachine {
        let mut program = crate::lang::parser::parse_hot(source).expect("test source parses");
        let mut compiler = crate::lang::compiler::Compiler::new();
        compiler
            .compile_program_unchecked(&mut program)
            .expect("test source compiles");
        let mut vm = VirtualMachine::new(
            compiler.get_program_arc(),
            None,
            compiler.get_function_mapping_arc(),
            compiler.get_core_functions_arc(),
            compiler.get_type_implementations_arc(),
            Arc::new(CoreVariableRegistry::new()),
            Some(val!({ "jit": jit })),
        );
        vm.execute().expect("namespace initialization runs");
        vm
    }

    /// The results of calling `function` with each of `calls`, first
    /// interpreted, then compiled from its first call; and whether it
    /// compiled.
    fn interpreted_and_compiled(
        source: &str,
        function: &str,
        calls: &[Vec<Val>],
    ) -> (Vec<Val>, Vec<Val>, bool) {
        let run = |jit: Val| {
            let mut vm = source_vm(source, jit);
            let results: Vec<Val> = calls
                .iter()
                .map(|args| {
                    vm.call_function_bypassing_unified_lookup(function, args)
                        .expect("the call runs")
                })
                .collect();
            let id = vm
                .program
                .functions
                .iter()
                .position(|f| f.name == function)
                .expect("the function exists") as FunctionId;
            (results, vm.jit_has_compiled_function(id))
        };
        let (interpreted, _) = run(val!({"mode": "disabled"}));
        let (compiled, was_compiled) = run(val!({"mode": "enabled", "threshold": 1}));
        (interpreted, compiled, was_compiled)
    }

    // A collecting flow whose arms all miss returns an empty collection of
    // its own. The compiled code returned the one empty collection it was
    // built with, which its caller then freed: later calls read freed
    // memory.
    #[test]
    fn jit_collecting_flows_with_no_matching_arm_match_the_interpreter() {
        let source = r#"
::t ns

pick-all fn (n: Int): Map {
    cond-all {
        eq(n, 1) => one { "a" }
        eq(n, 2) => two { "b" }
    }
}

pick-first fn (n: Int): Vec {
    picked: All<Vec> cond {
        eq(n, 1) => { "a" }
        eq(n, 2) => { "b" }
    }
    picked
}
"#;
        let calls: Vec<Vec<Val>> = (0..120i64).map(|i| vec![Val::Int(i % 3)]).collect();
        for function in ["::t/pick-all", "::t/pick-first"] {
            let (interpreted, compiled, was_compiled) =
                interpreted_and_compiled(source, function, &calls);
            assert!(was_compiled, "{function} compiles");
            assert_eq!(compiled, interpreted, "{function}");
        }
        let (interpreted, _, _) = interpreted_and_compiled(source, "::t/pick-all", &calls[..3]);
        assert_eq!(
            interpreted,
            vec![val!({}), val!({"one": "a"}), val!({"two": "b"})]
        );
    }

    // A binding in a cond branch gets its own variable: the compiled code
    // overwrote the parameter's, so the function's last line saw the
    // branch's value.
    #[test]
    fn jit_branch_binding_leaves_the_outer_binding() {
        let source = r#"
::t ns

shadow fn (x: Int): Map {
    y cond {
        gt(x, 0) => { x 5  add(x, 1) }
        => { 0 }
    }
    {y: y, x-after: x}
}
"#;
        let calls = vec![vec![val!(1)], vec![val!(0)], vec![val!(2)]];
        let (interpreted, compiled, was_compiled) =
            interpreted_and_compiled(source, "::t/shadow", &calls);
        assert!(was_compiled, "the function compiles");
        assert_eq!(compiled, interpreted);
        assert_eq!(compiled[0], val!({"y": 6, "x-after": 1}));
    }

    // An unqualified call resolves as the interpreter resolves it: the
    // namespace's alias or top-level lambda, never the one function anywhere
    // whose name ends in the call's name.
    #[test]
    fn jit_unqualified_calls_resolve_namespace_bindings_first() {
        let source = r#"
::geo ns

Circle type { radius: Dec }
Shape enum { Circle(Circle), Dot }

::other ns

label fn (x: Int): Str { "other" }

::app ns

Circle ::geo/Shape.Circle
label (x) { "local" }

make fn (r: Dec): Any { Circle({radius: r}) }
call-label fn (x: Int): Str { label(x) }
"#;
        let dec = |s: &str| Val::Dec(D256::from_str(s, Context::default()).expect("a Dec"));
        let (interpreted, compiled, was_compiled) =
            interpreted_and_compiled(source, "::app/make", &[vec![dec("4.0")], vec![dec("1.5")]]);
        assert!(was_compiled, "make compiles");
        assert_eq!(compiled, interpreted);
        let Val::Map(circle) = &compiled[0] else {
            panic!("make builds a typed value: {:?}", compiled[0]);
        };
        assert_eq!(
            crate::val::tagged_type_name(circle),
            Some("::geo/Shape.Circle")
        );
        let (interpreted, compiled, was_compiled) =
            interpreted_and_compiled(source, "::app/call-label", &[vec![val!(1)], vec![val!(2)]]);
        assert!(was_compiled, "call-label compiles");
        assert_eq!(compiled, interpreted);
        assert_eq!(compiled, vec![val!("local"), val!("local")]);
    }

    // A match arm's value test compares the subject as it is, as the
    // interpreter's `Eq` does: a Dec differs from an Int literal, and an Int
    // subject's type differs from a variant's. A match with no arm that names
    // `Result` takes an Ok by its value first.
    #[test]
    fn jit_match_value_arms_compare_the_subject_as_it_is() {
        let source = r#"
::t ns

Reply enum { Steps(Vec), Pending }

status fn (x: Result): Str {
    match x {
        "active" => { "on" }
        _ => { "default" }
    }
}

number-kind fn (x: Any): Str {
    match x {
        5 => { "int five" }
        5.0 => { "dec five" }
        _ => { "other" }
    }
}

pending-or-other fn (x: Any): Str {
    match x {
        Reply.Pending => { "pending" }
        _ => { "other" }
    }
}
"#;
        let dec = |s: &str| Val::Dec(D256::from_str(s, Context::default()).expect("a Dec"));
        let cases = [
            (
                "::t/status",
                vec![
                    vec![Val::ok(val!("active"))],
                    vec![val!("active")],
                    vec![Val::ok(val!("away"))],
                ],
                vec![val!("on"), val!("on"), val!("default")],
            ),
            (
                "::t/number-kind",
                vec![vec![dec("5.0")], vec![val!(5)], vec![val!(6)]],
                vec![val!("dec five"), val!("int five"), val!("other")],
            ),
            (
                "::t/pending-or-other",
                vec![vec![val!(3)], vec![val!(4)]],
                vec![val!("other"), val!("other")],
            ),
        ];
        for (function, calls, expected) in cases {
            let (interpreted, compiled, was_compiled) =
                interpreted_and_compiled(source, function, &calls);
            assert!(was_compiled, "{function} compiles");
            assert_eq!(interpreted, expected, "{function} interpreted");
            assert_eq!(compiled, expected, "{function} compiled");
        }
    }

    // A parallel flow's binding reads the sibling it depends on. The
    // compiled code ran the bindings one by one without binding them, so
    // the read failed; such a function stays interpreted.
    #[test]
    fn jit_declines_parallel_flows() {
        let source = r#"
::t ns

enrich fn (i: Int): Map {
    parallel {
        user mul(i, 2)
        orders add(user, 1)
    }
}
"#;
        let calls = vec![vec![val!(3)], vec![val!(149)]];
        let (interpreted, compiled, was_compiled) =
            interpreted_and_compiled(source, "::t/enrich", &calls);
        assert!(!was_compiled, "a parallel flow stays interpreted");
        assert_eq!(compiled, interpreted);
        assert_eq!(compiled[1], val!({"user": 298, "orders": 299}));
    }
}
