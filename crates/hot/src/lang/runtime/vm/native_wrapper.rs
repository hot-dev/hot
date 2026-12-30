//! Direct calls of the functions that only wrap a native.
//!
//! Most of hot-std's functions check their parameters' built-in types and
//! hand them to one native:
//!
//! ```hot
//! starts-with fn (s: Str, prefix: Str): Bool {
//!     call-lib(::hot::str/starts-with, [s, prefix])
//! }
//! ```
//!
//! When the arguments pass those checks as they are, the call is the native's,
//! so [`VirtualMachine::call_wrapped_native`] makes it without a frame, a
//! namespace switch, an argument Vec or a lookup of the native by name. Any
//! other call (a value to convert, a check that fails, a Result, a function
//! or iterator among the arguments, a recorded call, a `where` predicate) runs
//! the function as it is written.

use super::{VirtualMachine, VmResult, max_recursion_depth};
use crate::lang::ast::Value;
use crate::lang::bytecode::{
    BytecodeProgram, Constant, ConstantId, FunctionId, Instruction, RegisterId, TagClass,
    param_mask,
};
use crate::lang::hot::libmap::{HotLibFn, get_hotlib_map, is_pure_native};
use crate::lang::hot::r#type::HotResult;
use crate::lang::runtime::jit::CallTracing;
use crate::val::Val;
use ahash::AHashMap;
use std::rc::Rc;
use std::sync::atomic::Ordering;

/// A function whose body is the checks of its parameters' built-in types and
/// a `call-lib` of one pure native with every parameter, in order.
pub(super) struct NativeWrapper {
    name: &'static str,
    native: Native,
    /// Per parameter, the mask and `each` of its `CheckParam`, if it has one.
    checks: Box<[Option<(u32, bool)>]>,
    /// Whether each call looks for a cancel, as `guard_native` does before a
    /// native that may take long. Its I/O scope is left out: a pure native
    /// does no I/O but by an iterator, which no direct call has.
    checks_cancel: bool,
    /// Whether what it returns may be an updated typed value (see
    /// `check_updated_value`).
    updates: bool,
    /// Whether a run that counts its calls counts this one: it does each call
    /// of a function, but not a native that a name reaches with none.
    counted: bool,
}

#[derive(Clone, Copy)]
enum Native {
    Pure(fn(&[Val]) -> HotResult<Val>),
    /// A built-in type's constructor. It uses the VM for the arrows of a
    /// tagged Map alone, and is only called directly with other values.
    Constructor(fn(&mut VirtualMachine, &[Val]) -> HotResult<Val>),
    /// A native that looks at a Result. It uses the VM for a lazy argument
    /// alone, which no direct call has.
    Inspector(fn(&mut VirtualMachine, &[Val]) -> HotResult<Val>),
}

/// What this VM knows of the functions its calls reach.
#[derive(Default)]
pub(super) struct NativeWrappers {
    by_function: AHashMap<FunctionId, Option<Rc<NativeWrapper>>>,
    /// The wrapper a call from compiled code reaches, by the function it was
    /// compiled for and its arguments' kinds (see [`plain_kinds`]). `None`
    /// when dispatch, a conversion or a check has more to do.
    by_kinds: AHashMap<(FunctionId, u32), Option<Rc<NativeWrapper>>>,
    /// The same for an interpreted call of a core function by its bare name.
    by_name: AHashMap<String, AHashMap<u32, Option<Rc<NativeWrapper>>>>,
    /// By function id, the direct path a call may have (see
    /// [`VirtualMachine::direct_path`]). `None` until it is asked.
    direct_paths: Vec<Option<DirectPath>>,
    #[cfg(test)]
    disabled: bool,
}

impl NativeWrappers {
    /// Forget what a name reached, as more functions have names now.
    pub(super) fn forget_names(&mut self) {
        self.by_name.clear();
    }
}

/// How a call of a function may end without running it.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum DirectPath {
    /// It never does, like most functions that a project declares.
    None,
    /// A core function with a path of its own (see `core_fast_path`), which
    /// goes first: it asks less than the general one.
    Core,
    /// At the native that the function, or an overload of it, wraps.
    Native,
}

/// What a register of a wrapper's body holds.
#[derive(Clone)]
enum Held {
    Name(std::sync::Arc<str>),
    Param(usize),
    /// A Vec of every parameter, in order.
    Params,
    Answer(std::sync::Arc<str>),
}

impl NativeWrapper {
    /// `function_id` as a wrapper of a native, if its body is one.
    fn read(program: &BytecodeProgram, function_id: FunctionId) -> Option<Self> {
        let function = program.functions.get(function_id as usize)?;
        if function.is_variadic
            || function.flow_type.is_some()
            || function.lazy_params.contains(&true)
            || function.param_names.len() != function.arity as usize
            || program.local_functions.contains(&function_id)
        {
            return None;
        }
        let text = |constant: ConstantId| match program.constants.get(constant as usize)? {
            Constant::Val(Val::Str(text)) => Some(text.to_arc()),
            Constant::StringRef(text) | Constant::FunctionRef(text) => Some(text.clone()),
            _ => None,
        };
        let param = |constant| {
            let name = text(constant)?;
            function.param_names.iter().position(|p| **p == *name)
        };
        let mut checks = vec![None; function.param_names.len()];
        let mut registers: AHashMap<RegisterId, Held> = AHashMap::new();
        for instruction in &function.instructions {
            let (dest, held) = match instruction {
                Instruction::CheckParam {
                    var_name,
                    mask,
                    each,
                    ..
                } => {
                    let check = &mut checks[param(*var_name)?];
                    if check.is_some() {
                        return None;
                    }
                    *check = Some((*mask, *each));
                    continue;
                }
                Instruction::LoadConst { dest, constant } => (*dest, Held::Name(text(*constant)?)),
                Instruction::LoadFunctionRef {
                    dest,
                    function_name,
                } => (*dest, Held::Name(text(*function_name)?)),
                Instruction::LoadVar { dest, var_name } => (*dest, Held::Param(param(*var_name)?)),
                Instruction::Move { dest, src } => (*dest, registers.get(src)?.clone()),
                Instruction::MakeVec {
                    dest,
                    elements_start,
                    count,
                } => {
                    let in_order = (0..checks.len()).all(|index| {
                        let register = elements_start + index as RegisterId;
                        matches!(registers.get(&register), Some(Held::Param(at)) if *at == index)
                    });
                    if !in_order || *count as usize != checks.len() {
                        return None;
                    }
                    (*dest, Held::Params)
                }
                Instruction::CallLibBuiltin {
                    dest,
                    function,
                    args,
                } => match (registers.get(function)?, registers.get(args)?) {
                    (Held::Name(name), Held::Params) => (*dest, Held::Answer(name.clone())),
                    _ => return None,
                },
                Instruction::Return { value } => {
                    let Held::Answer(name) = registers.get(value)? else {
                        return None;
                    };
                    return Self::of_native(name, checks);
                }
                _ => return None,
            };
            registers.insert(dest, held);
        }
        None
    }

    fn of_native(name: &str, checks: Vec<Option<(u32, bool)>>) -> Option<Self> {
        let (name, native) = get_hotlib_map().get_key_value(name)?;
        // A writer is given its arguments, to write a collection nothing
        // else holds in place (see `execute_call_lib_owned`).
        if !is_pure_native(name) || crate::lang::hot::coll::owning_writer(name, &[]).is_some() {
            return None;
        }
        let native = match (native, name.strip_prefix("::hot::type/")) {
            (HotLibFn::LibFn(native), _) => Native::Pure(*native),
            (HotLibFn::VmAwareJitFn(native, _), Some("Str" | "Int" | "Dec" | "Bool")) => {
                Native::Constructor(*native)
            }
            (
                HotLibFn::VmAwareJitFn(native, _),
                Some("is-ok" | "is-err" | "is-result" | "ok-value" | "err-value"),
            ) => Native::Inspector(*native),
            _ => return None,
        };
        Some(Self {
            name,
            native,
            checks: checks.into(),
            checks_cancel: !VirtualMachine::is_memory_native(name),
            updates: name.starts_with("::hot::coll/"),
            counted: true,
        })
    }

    /// The native a call of the built-in type `name` with `args` makes, when
    /// hot-std declares no function for it (`Str`, `Int`): nothing checks
    /// them first.
    fn of_type(name: &str, args: &[Val]) -> Option<Self> {
        let wrapper = Self {
            counted: false,
            ..Self::of_native(name, vec![None; args.len()])?
        };
        args.iter().all(|arg| wrapper.takes(arg)).then_some(wrapper)
    }

    /// Whether the native itself can be called with `arg`, prepared for the
    /// function.
    fn takes(&self, arg: &Val) -> bool {
        match (arg, self.native) {
            (Val::Box(_), _) => false,
            (_, Native::Inspector(_)) => true,
            (Val::Map(map), Native::Constructor(_)) => crate::val::tagged_type_name(map).is_none(),
            // `call-lib` consumes a Result.
            (arg, _) => !VirtualMachine::is_result_shaped(arg),
        }
    }
}

const OK: u32 = 9;
const ERR: u32 = 10;

/// The kinds of `args`, four bits each below a leading one, when these say
/// everything a call reads of them before the callee runs but what a Dec, a
/// collection or a Result holds. `None` for a tagged Map other than a Result,
/// a function, an iterator, or more arguments than fit.
fn plain_kinds(args: &[Val]) -> Option<u32> {
    if args.len() > 7 {
        return None;
    }
    let mut kinds = 1;
    for arg in args {
        let kind = match arg {
            Val::Null => 0,
            Val::Bool(_) => 1,
            Val::Int(_) => 2,
            Val::Dec(_) => 3,
            Val::Str(_) => 4,
            Val::Vec(_) => 5,
            Val::Map(map) => match crate::val::tagged_type_name(map) {
                None => 6,
                Some("::hot::type/Result.Ok") if crate::val::is_tagged_wrapper(map) => OK,
                Some("::hot::type/Result.Err") if crate::val::is_tagged_wrapper(map) => ERR,
                Some(_) => return None,
            },
            Val::Bytes(_) => 7,
            Val::Byte(_) => 8,
            Val::Box(_) => return None,
        };
        kinds = kinds << 4 | kind;
    }
    Some(kinds)
}

impl VirtualMachine {
    /// Whether calls may skip a wrapper's body now: a traced call is recorded
    /// with its frame, and a `where` predicate pays for each instruction.
    fn calls_wrapped_natives(&mut self) -> bool {
        #[cfg(test)]
        if self.native_wrappers.disabled {
            return false;
        }
        self.call_tracing() != CallTracing::Recording && !self.in_constraint_predicate()
    }

    fn native_wrapper(&mut self, function_id: FunctionId) -> Option<Rc<NativeWrapper>> {
        if let Some(known) = self.native_wrappers.by_function.get(&function_id) {
            return known.clone();
        }
        let wrapper = NativeWrapper::read(&self.program, function_id).map(Rc::new);
        self.native_wrappers
            .by_function
            .insert(function_id, wrapper.clone());
        wrapper
    }

    /// The call of `function_id` with `args`, chosen, prepared and converted
    /// for it, when it wraps a native that takes them as they are. `None` for
    /// the function to run as it is written.
    pub(super) fn call_wrapped_native(
        &mut self,
        function_id: FunctionId,
        args: &[Val],
    ) -> Option<VmResult<Val>> {
        if !self.calls_wrapped_natives() || self.direct_path(function_id) == DirectPath::None {
            return None;
        }
        let wrapper = self.native_wrapper(function_id)?;
        if args.len() != wrapper.checks.len() {
            return None;
        }
        let passes = args.iter().zip(&wrapper.checks).all(|(arg, check)| {
            wrapper.takes(arg)
                && check.is_none_or(|(mask, each)| {
                    param_mask::passes(arg, mask, each) || self.is_record_at_map(arg, mask, each)
                })
        });
        passes.then(|| self.run_wrapped_native(&wrapper, args))?
    }

    /// A record passes at a `Map` parameter as it is (see
    /// `check_param_value`).
    fn is_record_at_map(&self, arg: &Val, mask: u32, each: bool) -> bool {
        !each
            && mask & param_mask::MAP != 0
            && matches!(arg, Val::Map(map) if crate::val::tagged_type_name(map)
                .is_some_and(|name| self.tag_class(name) == TagClass::Record))
    }

    /// The direct path that a call of `function_id` may have, whatever its
    /// arguments are.
    pub(crate) fn direct_path(&mut self, function_id: FunctionId) -> DirectPath {
        let index = function_id as usize;
        if let Some(Some(known)) = self.native_wrappers.direct_paths.get(index) {
            return *known;
        }
        let path = if self.core_fast_name(function_id).is_some() {
            DirectPath::Core
        } else if self.native_wrapper(function_id).is_some()
            || self.overload_set(function_id).is_some()
        {
            DirectPath::Native
        } else {
            DirectPath::None
        };
        if index < self.program.functions.len() {
            let known = &mut self.native_wrappers.direct_paths;
            if known.len() <= index {
                known.resize(index + 1, None);
            }
            known[index] = Some(path);
        }
        path
    }

    /// A call of `function_id` from compiled code, with its arguments as they
    /// came: [`Self::call_wrapped_native`] of the overload they choose, when
    /// they are of kinds that need no preparing or converting for it.
    pub(crate) fn call_wrapped_native_from_compiled(
        &mut self,
        function_id: FunctionId,
        args: &[Val],
    ) -> Option<VmResult<Val>> {
        if !self.may_skip_dispatch() {
            return None;
        }
        // The VM's own direct paths for a core function don't count the calls
        // they take. While calls are counted, one that they leave is the
        // function's.
        if self.call_tracing() == CallTracing::Counting
            && self.core_fast_name(function_id).is_some()
        {
            return None;
        }
        let key = (function_id, plain_kinds(args)?);
        let wrapper = match self.native_wrappers.by_kinds.get(&key) {
            Some(known) => known.clone(),
            None => {
                let wrapper = self.wrapper_for_kinds(function_id, args);
                self.native_wrappers.by_kinds.insert(key, wrapper.clone());
                wrapper
            }
        }?;
        self.call_wrapper_of_kinds(&wrapper, args)
    }

    /// An interpreted call of the core function `name` by its bare name, as
    /// [`Self::call_wrapped_native_from_compiled`] calls one. `None` where
    /// the name is bound to something else.
    pub(super) fn call_wrapped_native_by_name(
        &mut self,
        name: &str,
        args: &[Val],
    ) -> Option<VmResult<Val>> {
        if !self.may_skip_dispatch() {
            return None;
        }
        let kinds = plain_kinds(args)?;
        let known = self.native_wrappers.by_name.get(name);
        let wrapper = match known.and_then(|by_kinds| by_kinds.get(&kinds)) {
            Some(known) => known.clone(),
            None => {
                let core = self.core_variables.get(name)?;
                let qualified = format!("{}/{name}", core.namespace_path);
                let is_type = matches!(core.value, Value::TypeDef(_));
                let wrapper = if is_type || matches!(core.value, Value::Fn(_)) {
                    match self.find_best_function_overload(&qualified, args) {
                        Some(function_id) => self.wrapper_for_kinds(function_id, args),
                        None if is_type => NativeWrapper::of_type(&qualified, args).map(Rc::new),
                        None => None,
                    }
                } else {
                    None
                };
                let by_name = &mut self.native_wrappers.by_name;
                by_name
                    .entry(name.to_string())
                    .or_default()
                    .insert(kinds, wrapper.clone());
                wrapper
            }
        }?;
        // The order of `unified_variable_lookup`: the call's own bindings,
        // then the namespace's, then the core function.
        let bound = self.lookup_in_current_call(name).is_some()
            || self.moved_read.borrow().is_some()
            || self
                .namespace_variables
                .get(&self.current_namespace)
                .is_some_and(|variables| variables.contains_key(name));
        if bound {
            return None;
        }
        self.call_wrapper_of_kinds(&wrapper, args)
    }

    /// Whether a call may go to a wrapped native before its arguments are
    /// prepared and its depth is checked.
    fn may_skip_dispatch(&mut self) -> bool {
        self.calls_wrapped_natives()
            // A call written in meta runs when its value is passed on.
            && !self.meta_calls_read.load(Ordering::Relaxed)
            && self.user_function_depth < max_recursion_depth()
            && !crate::lang::runtime::limits::vm_stack_exhausted()
    }

    /// Call `wrapper`, found by the kinds of `args`, if they pass the checks
    /// that read more of them.
    fn call_wrapper_of_kinds(
        &mut self,
        wrapper: &NativeWrapper,
        args: &[Val],
    ) -> Option<VmResult<Val>> {
        // What a Vec holds isn't in its kind.
        let items_pass = args.iter().zip(&wrapper.checks).all(|(arg, check)| {
            check.is_none_or(|(mask, each)| !each || param_mask::passes(arg, mask, each))
        });
        items_pass.then(|| self.run_wrapped_native(wrapper, args))?
    }

    /// The wrapper a call of `function_id` with plain arguments of the kinds
    /// of `args` reaches, whatever their values are.
    fn wrapper_for_kinds(
        &mut self,
        function_id: FunctionId,
        args: &[Val],
    ) -> Option<Rc<NativeWrapper>> {
        let chosen = match self.overload_set(function_id) {
            None => function_id,
            // A choice may read a refinement, what a collection or an Ok
            // holds, or whether a Dec is whole.
            Some(set)
                if set.reads_values()
                    || args
                        .iter()
                        .any(|arg| matches!(arg, Val::Dec(_)) || Self::is_result_shaped(arg)) =>
            {
                return None;
            }
            Some(_) => self
                .overload_for_args(function_id, args)
                .ok()?
                .unwrap_or(function_id),
        };
        let wrapper = self.native_wrapper(chosen)?;
        if args.len() != wrapper.checks.len() {
            return None;
        }
        let passes = args.iter().enumerate().all(|(index, arg)| {
            let kept = !Self::is_result_shaped(arg) || self.program.keeps_param(chosen, index);
            kept && wrapper.takes(arg)
                && wrapper.checks[index].is_none_or(|(mask, each)| match each {
                    true => matches!(arg, Val::Vec(_)),
                    false => param_mask::accepts(arg, mask),
                })
        });
        let converts = self
            .lookup_typed_param_signature(chosen)
            .is_some_and(|expected| {
                args.iter().zip(expected.iter()).any(|(arg, param_type)| {
                    super::exact_number_for_param(arg, param_type).is_some()
                        || self.implicit_arrow(arg, param_type).is_some()
                })
            });
        (passes && !converts).then_some(wrapper)
    }

    /// Call `wrapper`'s native with arguments it takes as they are, as
    /// `execute_call_lib` calls it.
    fn run_wrapped_native(
        &mut self,
        wrapper: &NativeWrapper,
        args: &[Val],
    ) -> Option<VmResult<Val>> {
        let running = if wrapper.checks_cancel {
            self.check_execution_cancelled()
        } else {
            self.poll_execution_cancelled()
        };
        if let Err(err) = running {
            return Some(Err(err));
        }
        let answer = match wrapper.native {
            Native::Pure(native) => native(args),
            Native::Constructor(native) | Native::Inspector(native) => native(self, args),
        };
        // The run has halted: the function's own call says how, and counts.
        if matches!(answer, HotResult::Err(_)) && (self.has_failed() || self.has_cancelled()) {
            return None;
        }
        if wrapper.counted {
            self.count_call();
        }
        Some(match answer {
            HotResult::Ok(val) if wrapper.updates => {
                self.check_updated_value(wrapper.name, args, val)
            }
            HotResult::Ok(val) => Ok(val),
            HotResult::Err(err) => self.dispatch_hotlib_err(err),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lang::emitter::{CallCap, EngineEvent, EngineEventEmitter};
    use crate::lang::engine::Engine;
    use crate::lang::event::ExecutionContext;
    use crate::lang::runtime::jit::call_as_compiled_code;
    use crate::lang::runtime::vm::CallTarget;
    use crate::val;
    use indexmap::IndexMap;
    use std::sync::Arc;
    use std::sync::atomic::AtomicU64;
    use uuid::Uuid;

    /// A program compiled with hot-std, to run in more than one VM.
    struct App {
        program: Arc<BytecodeProgram>,
        ast: Arc<crate::lang::ast::HotAst>,
        function_mapping: Arc<IndexMap<String, FunctionId>>,
        core_functions: Arc<IndexMap<String, FunctionId>>,
        type_implementations: Arc<IndexMap<(String, String), String>>,
    }

    impl App {
        fn compile(source: &str) -> Self {
            let dir = tempfile::TempDir::new().expect("tempdir");
            std::fs::write(dir.path().join("app.hot"), source).expect("write source");
            let src = dir.path().to_string_lossy().to_string();
            let (_, artifacts) = Engine::compile_project_for_cache(
                &[src],
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .expect("compiles");
            Self {
                program: Arc::new(artifacts.program),
                ast: Arc::new(artifacts.hot_ast),
                function_mapping: Arc::new(artifacts.function_mapping),
                core_functions: Arc::new(artifacts.core_functions),
                type_implementations: Arc::new(artifacts.type_implementations),
            }
        }

        /// A VM of the program, its namespaces initialized, that calls wrapped
        /// natives directly, or never.
        fn vm(&self, direct: bool, conf: Option<Val>) -> VirtualMachine {
            let core_variables =
                crate::lang::compiler::core_registry::extract_core_variables_from_ast(
                    &self.ast.program,
                );
            let mut vm = VirtualMachine::new(
                Arc::clone(&self.program),
                Some(Arc::clone(&self.ast)),
                Arc::clone(&self.function_mapping),
                Arc::clone(&self.core_functions),
                Arc::clone(&self.type_implementations),
                Arc::new(core_variables),
                conf,
            );
            vm.native_wrappers.disabled = !direct;
            vm.execute().expect("the namespaces initialize");
            vm
        }

        /// The functions named `name`, one for each signature.
        fn functions(&self, name: &str) -> Vec<FunctionId> {
            let functions = self.program.functions.iter().enumerate();
            functions
                .filter(|(_, function)| function.name == name)
                .map(|(id, _)| id as FunctionId)
                .collect()
        }
    }

    /// Records a run's first `max` calls and has its VM count the rest, as the
    /// database's emitter does.
    struct Capped {
        max: u64,
        started: AtomicU64,
        cap: Arc<CallCap>,
    }

    impl EngineEventEmitter for Capped {
        fn emit(&self, event: EngineEvent) {
            if event.event_type == "call:start"
                && self.started.fetch_add(1, Ordering::Relaxed) == self.max
            {
                self.cap.pass();
            }
        }

        fn call_cap(&self, _run_id: Uuid) -> Option<Arc<CallCap>> {
            Some(Arc::clone(&self.cap))
        }
    }

    impl Capped {
        fn trace(vm: &mut VirtualMachine, max: u64) -> Arc<Self> {
            let emitter = Arc::new(Self {
                max,
                started: AtomicU64::new(0),
                cap: Arc::default(),
            });
            vm.set_emitter(Arc::clone(&emitter) as Arc<dyn EngineEventEmitter>);
            vm.set_execution_context(ExecutionContext::new(
                Uuid::now_v7(),
                Uuid::now_v7(),
                crate::db::run::RunType::Run.as_id(),
                None,
                None,
                None,
                None,
            ));
            emitter
        }

        /// The calls the run made, with an event or only counted.
        fn calls(&self) -> u64 {
            self.started.load(Ordering::Relaxed) + self.cap.counted()
        }
    }

    const VALUES: &str = r#"
::app ns

Meters type Int
Name type Str
Price type Dec
Tags type Vec<Str>
Item type { name: Str, count: Int }
Shape enum { Circle(Dec), Dot }

values fn (): Vec { [
    null, true, false, 0, 3, -2, 9223372036854775807, 1.5, 2.0, -0.5,
    "", "a", "Hello, World", "12", "é😀 ß", "a,b", "2024-01-31T10:00:00Z",
    [], [1, 2], ["a", "b"], ["a", 1], [null], [[1], [2]], ["a", ok("b")],
    {}, {a: 1}, {a: {b: 2}, name: "x"}, {"$type": "customer", id: 1},
    {"$type": "::nowhere/T", "$val": 3}, Bytes("abc"), Byte(7),
    Meters(5), Name("Ann"), Price(2.5), Tags(["a"]), Item({name: "pen", count: 2}),
    Shape.Circle(1.5), Shape.Dot, uppercase, (x) { x }, ::hot::coll/first,
    ok(5), ok("text"), ok([1, "a"]), err("bad"), err({code: 4}),
] }

// One value of each kind a call treats in its own way.
kinds fn (): Vec { [
    3, "a", 1.5, 2.0, true, null, [1, 2], ["a", ok("b")], {a: 1}, Bytes("abc"),
    Byte(7), Meters(5), Item({name: "pen", count: 2}), Shape.Circle(1.5),
    (x) { x }, ok(5), err("bad"),
] }
"#;

    /// The Vec the function `name` returns.
    fn vec_of(vm: &mut VirtualMachine, name: &str) -> Vec<Val> {
        match vm.call_function_bypassing_unified_lookup(name, &[]) {
            Ok(Val::Vec(items)) => items.to_vec(),
            other => panic!("{name}: {other:?}"),
        }
    }

    /// What a call left behind: its answer, or its halt, with the failure it
    /// recorded.
    fn outcome<T: std::fmt::Debug>(vm: &VirtualMachine, answer: T) -> String {
        let failure = vm.get_failure().map(|f| {
            format!(
                "{:?} {:?} {} {}",
                f.msg, f.data, f.plain_vm_error, f.consumed
            )
        });
        vm.reset_failure_state();
        format!("{answer:?} {failure:?}")
    }

    /// Every list of up to `arity` of `choices`, and one with an argument too
    /// many for each longest.
    fn argument_lists(choices: &[Val], arity: usize) -> Vec<Vec<Val>> {
        let mut lists: Vec<Vec<Val>> = vec![vec![]];
        let mut shorter = 0;
        for index in 0..=arity {
            let choices = &choices[..if index == arity { 1 } else { choices.len() }];
            for list in std::mem::replace(&mut shorter, lists.len())..lists.len() {
                for value in choices {
                    let mut longer = lists[list].clone();
                    longer.push(value.clone());
                    lists.push(longer);
                }
            }
        }
        lists
    }

    /// A call of the core function `name` as an interpreted call makes it.
    fn call_by_name(vm: &mut VirtualMachine, name: &str, args: &[Val]) -> String {
        let name = Val::from(name);
        let answer = vm
            .prepare_call_args(CallTarget::Value(&name), args.to_vec())
            .and_then(|args| vm.call_function_val_owned(name.clone(), args))
            .map_err(|error| error.to_string());
        outcome(vm, answer)
    }

    /// Whether the last calls of `name` found a native to call directly.
    fn wrapped_by_name(vm: &VirtualMachine, name: &str) -> bool {
        let known = vm.native_wrappers.by_name.get(name);
        known.is_some_and(|by_kinds| by_kinds.values().any(Option::is_some))
    }

    /// Call every function that wraps a native with each list `lists` gives for
    /// it: as a value, from compiled code, from compiled code through its name
    /// and by its bare name. It answers and fails as its body does, and where
    /// the run counts its calls, it counts as many.
    fn check_every_wrapper(
        counting: bool,
        lists: impl Fn(&[Val], &[Val], &NativeWrapper) -> Vec<Vec<Val>>,
    ) {
        let app = App::compile(VALUES);
        let mut direct = app.vm(true, None);
        let mut written = app.vm(false, None);
        let values = vec_of(&mut direct, "::app/values");
        let kinds = vec_of(&mut direct, "::app/kinds");
        let runs = counting.then(|| [&mut direct, &mut written].map(|vm| Capped::trace(vm, 0)));

        let mut wrappers = 0;
        for id in 0..app.program.functions.len() as FunctionId {
            let Some(wrapper) = direct.native_wrapper(id) else {
                continue;
            };
            wrappers += 1;
            if wrapper.name == "::hot::coll/shuffle" {
                continue; // Its answer is another one each time.
            }
            let name = &app.program.functions[id as usize].name;
            let bare = name.rsplit('/').next().expect("a name").to_string();
            let core = direct.core_variables.get(&bare);
            let is_core =
                core.is_some_and(|core| format!("{}/{bare}", core.namespace_path) == *name);
            for args in lists(&values, &kinds, &wrapper) {
                let called = |vm: &mut VirtualMachine| {
                    let value = vm
                        .execute_compiled_user_function(id, &args)
                        .map_err(|error| error.to_string());
                    let value = outcome(vm, value);
                    let compiled = call_as_compiled_code(vm, id, false, &args);
                    let compiled = outcome(vm, compiled);
                    let by_name = call_as_compiled_code(vm, id, true, &args);
                    let by_name = outcome(vm, by_name);
                    let bare = is_core.then(|| call_by_name(vm, &bare, &args));
                    (value, compiled, by_name, bare)
                };
                assert_eq!(called(&mut direct), called(&mut written), "{name} {args:?}");
                if let Some([direct, written]) = &runs {
                    assert_eq!(direct.calls(), written.calls(), "{name} {args:?}");
                }
            }
        }
        assert!(wrappers > 100, "only {wrappers} wrappers");
        assert!(wrapped_by_name(&direct, "uppercase"));
        assert!(!wrapped_by_name(&written, "uppercase"));
    }

    /// Arguments that pass the wrapper's checks, from `kinds`.
    fn fitting(kinds: &[Val], wrapper: &NativeWrapper) -> Vec<Val> {
        let fits = |check: &Option<(u32, bool)>| {
            let fits = |value: &&Val| {
                check.is_none_or(|(mask, each)| param_mask::passes(value, mask, each))
            };
            kinds.iter().find(fits).cloned().unwrap_or(Val::Null)
        };
        wrapper.checks.iter().map(fits).collect()
    }

    /// Arguments the function takes, then each kind of value in place of each
    /// of them, and an argument too few and too many.
    #[test]
    fn a_direct_call_answers_as_the_functions_body_does() {
        check_every_wrapper(false, |_, kinds, wrapper| {
            let fitting = fitting(kinds, wrapper);
            let mut lists = vec![fitting.clone()];
            for index in 0..fitting.len() {
                for value in kinds {
                    let mut args = fitting.clone();
                    args[index] = value.clone();
                    lists.push(args);
                }
            }
            lists.push(fitting[..fitting.len().saturating_sub(1)].to_vec());
            lists.push([fitting, vec![Val::Null]].concat());
            lists
        });
    }

    #[test]
    fn a_direct_call_counts_as_the_functions_own_does() {
        check_every_wrapper(true, |_, kinds, wrapper| {
            let fitting = fitting(kinds, wrapper);
            let refused = vec![Val::err(Val::from("bad")); fitting.len()];
            let nulls = vec![Val::Null; fitting.len()];
            vec![fitting, refused, nulls]
        });
    }

    /// A run counts the same calls whether its cap leaves some, all or none of
    /// them unrecorded.
    #[test]
    fn a_run_with_direct_calls_counts_the_calls_it_would_have_recorded() {
        let app = App::compile(
            r#"
::app ns

clean fn (row: Any): Map {
    name trim(uppercase(row.name))
    {
        name: name,
        short: starts-with(name, "A"),
        size: length(name),
        keys: keys(row),
        whole: floor(row.count),
        text: Str(row.count),
        bad: is-err(uppercase(row.count)),
    }
}
cleaned fn (): Vec {
    map(range(60), (i) { clean({name: ` ann ${i} `, count: add(i, 0.5)}) })
}
"#,
        );
        for conf in [
            val!({"jit": {"mode": "disabled"}}),
            val!({"jit": {"mode": "enabled", "threshold": 1}}),
            val!({"jit": {"mode": "enabled", "threshold": 20}}),
        ] {
            let mut counted = None;
            for (direct, max) in [
                (false, u64::MAX),
                (false, 0),
                (true, u64::MAX),
                (true, 100),
                (true, 0),
            ] {
                let mut vm = app.vm(direct, Some(conf.clone()));
                let run = Capped::trace(&mut vm, max);
                let cleaned = vec_of(&mut vm, "::app/cleaned");
                assert_eq!(cleaned[59].get("text"), Some(val!("59.5")));
                let expected = *counted.get_or_insert(run.calls());
                assert!(expected > 300, "{expected}");
                assert_eq!(run.calls(), expected, "{conf:?} {direct} {max}");
                if direct && max == 0 {
                    for id in app.functions("::hot::str/uppercase") {
                        let calls = vm
                            .jit
                            .function_profile(id)
                            .map(|profile| profile.call_count);
                        assert!(calls.unwrap_or(0) <= 60, "only those it refuses");
                    }
                }
            }
        }
    }

    #[test]
    #[ignore = "calls every wrapper with every pair of values, for minutes"]
    fn a_direct_call_answers_as_the_functions_body_does_for_every_pair_of_values() {
        check_every_wrapper(false, |values, _, wrapper| {
            let arity = wrapper.checks.len();
            // One value of a kind or two, for the functions of three parameters.
            let few: Vec<Val> = values.iter().step_by(4).cloned().collect();
            argument_lists(if arity > 2 { &few } else { values }, arity)
        });
    }

    /// The built-in types hot-std declares no constructor function for.
    #[test]
    fn a_type_called_by_name_answers_as_its_native_does() {
        let app = App::compile(VALUES);
        let mut direct = app.vm(true, None);
        let mut written = app.vm(false, None);
        let values = vec_of(&mut direct, "::app/values");
        for name in [
            "Str", "Int", "Dec", "Bool", "Byte", "Bytes", "Vec", "Map", "Null",
        ] {
            for args in argument_lists(&values, 1) {
                assert_eq!(
                    call_by_name(&mut direct, name, &args),
                    call_by_name(&mut written, name, &args),
                    "{name} {args:?}"
                );
            }
        }
        for name in ["Str", "Int", "Dec", "Bool"] {
            assert!(wrapped_by_name(&direct, name), "{name}");
        }
    }

    fn wraps(vm: &mut VirtualMachine, app: &App, name: &str) -> bool {
        let functions = app.functions(name);
        assert!(!functions.is_empty(), "no {name}");
        functions.iter().any(|&id| vm.native_wrapper(id).is_some())
    }

    #[test]
    fn only_a_checked_call_of_a_pure_native_with_every_parameter_wraps_it() {
        let app = App::compile(
            r#"
::app ns

plain fn (s: Str): Str { call-lib(::hot::str/uppercase, [s]) }
unchecked fn (s) { call-lib(::hot::str/uppercase, [s]) }
swapped fn (a: Str, b: Str): Bool { call-lib(::hot::str/starts-with, [b, a]) }
fewer fn (a: Str, b: Str): Str { call-lib(::hot::str/uppercase, [a]) }
more fn (a: Str): Bool { call-lib(::hot::str/starts-with, [a, "x"]) }
refined fn (s: Str where not(is-empty(%))): Str { call-lib(::hot::str/uppercase, [s]) }
deferred fn (lazy s) { call-lib(::hot::str/uppercase, [s]) }
after fn (s: Str): Str { lowercase(call-lib(::hot::str/uppercase, [s])) }
clock fn () { call-lib(::hot::time/now, []) }
"#,
        );
        let mut vm = app.vm(true, None);
        let wrapping: Vec<&str> = [
            "plain",
            "unchecked",
            "swapped",
            "fewer",
            "more",
            "refined",
            "deferred",
            "after",
            "clock",
        ]
        .into_iter()
        .filter(|name| wraps(&mut vm, &app, &format!("::app/{name}")))
        .collect();
        assert_eq!(wrapping, ["plain", "unchecked"]);
        for name in [
            "::hot::str/uppercase",
            "::hot::str/starts-with",
            "::hot::math/floor",
            "::hot::coll/keys",
            "::hot::type/is-err",
        ] {
            assert!(wraps(&mut vm, &app, name), "{name}");
        }
        // It takes its collection to write it in place.
        assert!(!wraps(&mut vm, &app, "::hot::coll/assoc"));
    }

    /// Compiled code runs no frame of `uppercase`, and a name the program
    /// binds is still the program's.
    #[test]
    fn compiled_code_calls_a_wrapped_native_without_its_function() {
        let app = App::compile(
            r#"
::app ns

capitalize fn (s: Str): Str { lowercase(s) }
shout fn (s: Str): Str { concat(uppercase(s), capitalize(s)) }
shouted fn (): Vec { map(range(200), (i) { shout(`a${i}`) }) }

trim fn (s: Str): Str { `mine ${s}` }
floor (n) { `bound ${n}` }
own fn (s: Str): Vec {
    ceil (n) { `local ${n}` }
    [trim(s), floor(s), ceil(s), lowercase(s)]
}
owned fn (): Vec { map(range(200), (i) { own("A") }) }
"#,
        );
        for threshold in [1, 100, 1_000_000] {
            let mut vm = app.vm(true, Some(val!({"jit": {"threshold": threshold}})));
            let shouted = vec_of(&mut vm, "::app/shouted");
            assert_eq!(shouted[199], Val::from("A199a199"));
            let own = val!(["mine A", "bound A", "local A", "a"]);
            assert_eq!(vec_of(&mut vm, "::app/owned"), vec![own; 200]);
            for id in app.functions("::hot::str/uppercase") {
                assert!(
                    vm.jit.function_profile(id).is_none(),
                    "called at {threshold}"
                );
            }
        }
    }
}
