//! Compiled code's limits and resources: the stack guard and the call-depth
//! cap, self tail calls, closures, code memory, Dec constants, contained
//! helper panics, finalization and call tracing.

use super::*;
use crate::lang::compiler::core_registry::CoreVariableRegistry;
use crate::lang::emitter::{CallCap, EngineEvent, EngineEventEmitter};
use crate::lang::event::ExecutionContext;
use crate::val;
use crate::val::ValIndexMap;
use std::sync::Mutex;

/// `source` compiled and its namespaces initialized, with `jit` as the VM's
/// JIT config.
fn source_vm(source: &str, jit: Val) -> VirtualMachine {
    source_vm_compiled(source, jit, false)
}

/// `source` compiled, with the compiler's checks when `checked`, and its
/// namespaces initialized, with `jit` as the VM's JIT config.
fn source_vm_compiled(source: &str, jit: Val, checked: bool) -> VirtualMachine {
    configured_vm(source, val!({ "jit": jit }), checked)
}

fn configured_vm(source: &str, conf: Val, checked: bool) -> VirtualMachine {
    let mut program = crate::lang::parser::parse_hot(source).expect("test source parses");
    let mut compiler = crate::lang::compiler::Compiler::new();
    if checked {
        compiler
            .compile_program(&mut program)
            .expect("test source compiles");
    } else {
        compiler
            .compile_program_unchecked(&mut program)
            .expect("test source compiles");
    }
    let mut vm = VirtualMachine::new(
        compiler.get_program_arc(),
        None,
        compiler.get_function_mapping_arc(),
        compiler.get_core_functions_arc(),
        compiler.get_type_implementations_arc(),
        Arc::new(CoreVariableRegistry::new()),
        Some(conf),
    );
    vm.execute().expect("namespace initialization runs");
    vm
}

fn compiled_vm(source: &str) -> VirtualMachine {
    source_vm(source, val!({"mode": "enabled", "threshold": 1}))
}

fn interpreted_vm(source: &str) -> VirtualMachine {
    source_vm(source, val!({"mode": "disabled"}))
}

fn function_id(vm: &VirtualMachine, name: &str) -> FunctionId {
    vm.program
        .functions
        .iter()
        .position(|f| f.name == name)
        .expect("the function exists") as FunctionId
}

fn call(vm: &mut VirtualMachine, name: &str, args: &[Val]) -> Result<Val, String> {
    vm.call_function_bypassing_unified_lookup(name, args)
        .map_err(|err| err.to_string())
}

/// Run `f` on a thread with the stack the VM's threads get.
fn on_vm_thread<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    std::thread::Builder::new()
        .stack_size(VM_THREAD_STACK_SIZE)
        .spawn(f)
        .expect("the thread starts")
        .join()
        .expect("the thread finishes")
}

/// Run `f` once the stack pointer is within `margin` bytes above `limit`.
fn near_stack_limit<T>(limit: u64, margin: u64, f: &mut dyn FnMut() -> T) -> T {
    let pad = [0u8; 4096];
    std::hint::black_box(&pad);
    let anchor = 0u64;
    let sp = std::ptr::addr_of!(anchor) as u64;
    let result = if sp > limit + margin {
        near_stack_limit(limit, margin, f)
    } else {
        f()
    };
    std::hint::black_box(&pad);
    result
}

/// `::t/sum-down(n)`: `n + sum-down(n - 1)`, down to 0, as a self-call by
/// function id, which compiled code makes natively.
fn sum_down_vm(jit: Val) -> VirtualMachine {
    let mut program = BytecodeProgram::new();
    let one = program.constants.len() as u32;
    program.constants.push(Constant::Val(val!(1)));
    let zero = program.constants.len() as u32;
    program.constants.push(Constant::Val(val!(0)));
    let n = program.constants.len() as u32;
    program.constants.push(Constant::Val(val!("n")));
    program.functions.push(FunctionInfo {
        moves: Vec::new(),
        name: "::t/sum-down".to_string(),
        namespace: "::t".to_string(),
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
                var_name: n,
            },
            Instruction::LoadConst {
                dest: 1,
                constant: one,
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
                constant: zero,
            },
            Instruction::Return { value: 3 },
            Instruction::LoadVar {
                dest: 4,
                var_name: n,
            },
            Instruction::LoadVar {
                dest: 5,
                var_name: n,
            },
            Instruction::LoadConst {
                dest: 6,
                constant: one,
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
    VirtualMachine::new(
        Arc::new(program),
        None,
        Arc::new(indexmap::IndexMap::<String, FunctionId>::new()),
        Arc::new(indexmap::IndexMap::<String, FunctionId>::new()),
        Arc::new(indexmap::IndexMap::<(String, String), String>::new()),
        Arc::new(CoreVariableRegistry::new()),
        Some(val!({ "jit": jit })),
    )
}

fn sum_down(vm: &mut VirtualMachine, n: i64) -> Result<Val, String> {
    vm.execute_compiled_user_function(0, &[Val::Int(n)])
        .map_err(|err| err.to_string())
}

#[test]
fn cancellation_exits_interpreted_and_jitted_tail_loops() {
    for enabled in [false, true] {
        let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let token = cancel.clone();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let thread = std::thread::Builder::new()
            .stack_size(VM_THREAD_STACK_SIZE)
            .spawn(move || {
                let mode = if enabled { "enabled" } else { "disabled" };
                let mut vm = source_vm(TAIL_SOURCE, val!({"mode": mode, "threshold": 1}));
                let id = function_id(&vm, "::t/flags");
                call(&mut vm, "::t/flags", &[Val::Int(1), Val::Bool(false)]).unwrap();
                if enabled {
                    assert!(vm.jit_has_compiled_function(id));
                }
                vm.set_external_cancel(token);
                ready_tx.send(()).unwrap();
                done_tx
                    .send(call(
                        &mut vm,
                        "::t/flags",
                        &[Val::Int(i64::MAX), Val::Bool(false)],
                    ))
                    .unwrap();
            })
            .unwrap();
        ready_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(30));
        cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        let error = done_rx
            .recv_timeout(std::time::Duration::from_secs(3))
            .expect("VM must stop inside the worker grace period")
            .unwrap_err();
        assert!(error.contains("Execution cancelled"), "{error}");
        thread.join().unwrap();
    }
}

#[test]
fn cancellation_exits_jitted_non_tail_recursion() {
    let token = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let cancel = token.clone();
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let thread = std::thread::Builder::new().stack_size(VM_THREAD_STACK_SIZE).spawn(move || {
        let source = "::t ns\nfib fn cond (n: Int): Int { lt(n, 2) => { n } => { add(fib(sub(n, 1)), fib(sub(n, 2))) } }";
        let mut vm = source_vm(source, val!({"mode": "enabled", "threshold": 1}));
        assert_eq!(call(&mut vm, "::t/fib", &[Val::Int(4)]).unwrap(), Val::Int(3));
        assert!(vm.jit_has_compiled_function(function_id(&vm, "::t/fib")));
        vm.set_external_cancel(token);
        ready_tx.send(()).unwrap();
        done_tx.send(call(&mut vm, "::t/fib", &[Val::Int(45)])).unwrap();
    }).unwrap();
    ready_rx
        .recv_timeout(std::time::Duration::from_secs(10))
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(30));
    cancel.store(true, std::sync::atomic::Ordering::Relaxed);
    let error = done_rx
        .recv_timeout(std::time::Duration::from_secs(3))
        .expect("recursive compiled calls must observe cancellation")
        .unwrap_err();
    assert!(error.contains("Execution cancelled"), "{error}");
    thread.join().unwrap();
}

// Each call loops fewer times than a tail loop's checks are apart, and the
// calls three and more levels down are made from depths that don't check
// either, so nothing between two calls of the outermost one noticed.
#[test]
fn cancellation_exits_jitted_recursion_with_short_tail_loops() {
    let token = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let cancel = token.clone();
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let thread = std::thread::Builder::new()
        .stack_size(VM_THREAD_STACK_SIZE)
        .spawn(move || {
            let source = r#"::t ns
nest fn cond (d: Int, n: Int, turns: Int, acc: Int): Int {
    lt(n, 1) => { acc }
    lt(d, 1) => { nest(d, sub(n, 1), turns, mod(add(mul(acc, 3), 1), 1000003)) }
    => { nest(d, sub(n, 1), turns, nest(sub(d, 1), turns, turns, acc)) }
}
"#;
            let mut vm = source_vm(source, val!({"mode": "enabled", "threshold": 1}));
            let args = |depth: i64, turns: i64| {
                [
                    Val::Int(depth),
                    Val::Int(turns),
                    Val::Int(turns),
                    Val::Int(1),
                ]
            };
            call(&mut vm, "::t/nest", &args(2, 2)).unwrap();
            assert!(vm.jit_has_compiled_function(function_id(&vm, "::t/nest")));
            vm.set_external_cancel(token);
            ready_tx.send(()).unwrap();
            done_tx
                .send(call(&mut vm, "::t/nest", &args(6, 1000)))
                .unwrap();
        })
        .unwrap();
    ready_rx
        .recv_timeout(std::time::Duration::from_secs(10))
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(30));
    cancel.store(true, std::sync::atomic::Ordering::Relaxed);
    let error = done_rx
        .recv_timeout(std::time::Duration::from_secs(3))
        .expect("nested short loops must observe cancellation")
        .unwrap_err();
    assert!(error.contains("Execution cancelled"), "{error}");
    thread.join().unwrap();
}

const DEPTH_SOURCE: &str = r#"
::t ns

depth fn (n: Int): Int {
    cond {
        eq(n, 0) => { 0 }
        => { add(1, depth(sub(n, 1))) }
    }
}
"#;

// Compiled self-recursion went on past `HOT_MAX_RECURSION_DEPTH`, which the
// interpreter enforces, so whether a call failed depended on the JIT.
#[test]
fn compiled_self_recursion_stops_at_the_depth_cap() {
    on_vm_thread(|| {
        let max = max_recursion_depth() as i64;
        // The deepest call either tier makes: one frame per n, and 0.
        let deepest = max - 1;
        let mut compiled = sum_down_vm(val!({"mode": "enabled", "threshold": 1}));
        assert_eq!(
            sum_down(&mut compiled, deepest),
            Ok(Val::Int(deepest * (deepest + 1) / 2))
        );
        assert!(compiled.jit_has_compiled_function(0));
        let err = sum_down(&mut compiled, max).expect_err("one frame more fails");
        assert!(err.contains("recursion limit reached"), "{err}");
        // The VM goes on after the refused call.
        assert_eq!(sum_down(&mut compiled, 3), Ok(val!(6)));
        // The interpreter refuses the same depth.
        let mut interpreted = interpreted_vm(DEPTH_SOURCE);
        assert_eq!(
            call(&mut interpreted, "::t/depth", &[Val::Int(deepest)]),
            Ok(Val::Int(deepest))
        );
        let err = call(&mut interpreted, "::t/depth", &[Val::Int(max)])
            .expect_err("one frame more fails");
        assert!(err.contains("recursion limit reached"), "{err}");
    });
}

// A stack guard anchored where its thread first ran compiled code sat below
// the end of the stack when that first call was already deep, so deep
// compiled recursion overflowed the stack and aborted the process.
#[test]
fn jit_stack_limit_from_a_deep_first_call_stays_in_the_stack() {
    on_vm_thread(|| {
        let anchor = 0u64;
        let top = std::ptr::addr_of!(anchor) as u64;
        // 30 MB down, where the old guard put its limit 60 MB lower still:
        // past the end of a 64 MiB stack.
        let deep = top - 30_000_000;
        near_stack_limit(deep, 0, &mut || {
            let anchor = 0u64;
            let sp = std::ptr::addr_of!(anchor) as u64;
            let limit = jit_stack_limit();
            let bottom = top - VM_THREAD_STACK_SIZE as u64;
            assert!(limit > bottom, "the limit is inside the stack");
            assert!(limit < sp, "the limit is below the deep call");
            assert!(
                limit - bottom <= JIT_STACK_RESERVE + 1024 * 1024,
                "the limit is a reserve's distance from the end of the stack"
            );
        });
    });
}

// A compiled call that ran out of stack deep in its recursion returned the
// "out of stack before starting" result, so the interpreter ran the whole
// call again, repeating every effect it had already had.
#[test]
fn stack_exhaustion_inside_compiled_code_fails_the_call() {
    on_vm_thread(|| {
        let mut vm = sum_down_vm(val!({"mode": "enabled", "threshold": 1}));
        assert_eq!(sum_down(&mut vm, 10), Ok(val!(55)));
        let args = [val!(3000)];
        let compiled = vm
            .jit_state_mut()
            .compiled_function(0, &args)
            .expect("sum-down compiled");
        let limit = jit_stack_limit();
        let prev = set_jit_vm_ptr(&mut vm as *mut VirtualMachine);
        // Room to start, not to recurse 3,000 deep.
        let started = near_stack_limit(limit, 32 * 1024, &mut || compiled.try_call(&args));
        // No room to start: the interpreter runs the call.
        let refused = near_stack_limit(limit, 0, &mut || compiled.try_call(&args));
        // With the stack back, the same code runs the call.
        let rerun = compiled.try_call(&args);
        set_jit_vm_ptr(prev);
        let err = started.expect_err("running out of stack fails the call");
        assert!(err.contains("Native stack budget exhausted"), "{err}");
        assert_eq!(refused, Ok(None));
        assert_eq!(rerun, Ok(Some(val!(4501500))));
    });
}

const TAIL_SOURCE: &str = r#"
::t ns

id fn (x) { x }

total fn (items: Vec, i: Int, acc: Dec): Dec {
    cond {
        eq(i, length(items)) => { acc }
        => { total(items, add(i, 1), add(acc, items[i].price)) }
    }
}

untyped-total fn (items: Vec, i: Int, acc) {
    cond {
        eq(i, length(items)) => { acc }
        => { untyped-total(items, add(i, 1), add(acc, items[i].price)) }
    }
}

flags fn (n: Int, flag: Bool): Bool {
    cond {
        eq(n, 0) => { flag }
        => { flags(sub(n, 1), id(eq(mod(n, 3), 0))) }
    }
}

nulls fn (n: Int, v: Null): Int {
    cond {
        eq(n, 0) => { n }
        => { nulls(sub(n, 1), id(v)) }
    }
}

swap fn (n: Int, a: Dec, b: Dec): Vec {
    cond {
        eq(n, 0) => { [a, b] }
        => { swap(sub(n, 1), b, a) }
    }
}
"#;

// A self tail call whose argument is an owned Dec, Bool or Null (a field
// read, an arithmetic result kept as a value, a call's result) for a
// parameter the loop holds raw was made as a nested call through the VM:
// each iteration nested, so long loops hit the depth cap (or ran a worker
// out of memory). And two Dec parameters swapped by a tail call read each
// other's new value.
#[test]
fn self_tail_calls_with_owned_arguments_loop() {
    on_vm_thread(|| {
        let price = Val::Dec(D256::from(5) / D256::from(2));
        let items = |n: usize| {
            Val::vec(
                (0..n)
                    .map(|_| {
                        let mut item = ValIndexMap::default();
                        item.insert(val!("price"), price.clone());
                        Val::map(item)
                    })
                    .collect(),
            )
        };
        let zero =
            Val::Dec(D256::from_str("0.00", fastnum::decimal::Context::default()).expect("a Dec"));
        let one = Val::Dec(D256::from(1));
        let two = Val::Dec(D256::from(2));
        // Short calls the interpreter's results are compared with, then
        // loops past the depth cap, which a nested call per iteration fails.
        let calls = |n: usize| -> Vec<(&str, Vec<Val>)> {
            vec![
                ("::t/total", vec![items(n), val!(0), zero.clone()]),
                ("::t/untyped-total", vec![items(n), val!(0), zero.clone()]),
                ("::t/flags", vec![Val::Int(n as i64), val!(false)]),
                ("::t/nulls", vec![Val::Int(n as i64), Val::Null]),
                (
                    "::t/swap",
                    vec![Val::Int(n as i64), one.clone(), two.clone()],
                ),
            ]
        };
        let mut compiled = compiled_vm(TAIL_SOURCE);
        let mut interpreted = interpreted_vm(TAIL_SOURCE);
        for (name, args) in calls(41) {
            let expected = call(&mut interpreted, name, &args).expect("the interpreter runs it");
            assert_eq!(call(&mut compiled, name, &args), Ok(expected), "{name}");
            assert!(
                compiled.jit_has_compiled_function(function_id(&compiled, name)),
                "{name} compiles"
            );
        }
        // An even count, so the swaps end where they started.
        let long = (max_recursion_depth() + 100) & !1;
        let results: Vec<_> = calls(long)
            .into_iter()
            .map(|(name, args)| call(&mut compiled, name, &args))
            .collect();
        let total = Val::Dec(D256::from(long as u64) * D256::from(5) / D256::from(2));
        assert_eq!(
            results,
            vec![
                Ok(total.clone()),
                Ok(total),
                Ok(Val::Bool(false)),
                Ok(val!(0)),
                // An even number of swaps.
                Ok(Val::vec(vec![one, two])),
            ]
        );
    });
}

// Each closure with captures made by compiled code leaked, with everything
// it captured, for the life of the process.
#[test]
fn compiled_closures_release_their_captures() {
    let source = r#"
::t ns

make fn (label: Str) { (x) { label } }
"#;
    let mut vm = compiled_vm(source);
    let label: Arc<str> = Arc::from("captured");
    for _ in 0..200 {
        let closure =
            call(&mut vm, "::t/make", &[Val::from(Arc::clone(&label))]).expect("make runs");
        drop(closure);
    }
    assert!(vm.jit_has_compiled_function(function_id(&vm, "::t/make")));
    assert_eq!(Arc::strong_count(&label), 1, "no closure holds the label");
}

// A function the JIT declined with an `unsupported.*` reason was compiled
// again, up to the same bailout, on every call.
#[test]
fn a_declined_signature_is_compiled_once() {
    let source = r#"
::t ns

pick fn (x: Int, lazy y: Int): Int { x }
"#;
    let mut vm = compiled_vm(source);
    let id = function_id(&vm, "::t/pick");
    for _ in 0..20 {
        assert_eq!(call(&mut vm, "::t/pick", &[val!(1), val!(2)]), Ok(val!(1)));
    }
    let profile = vm.jit_function_profile(id).expect("pick is profiled");
    assert!(!profile.do_not_jit, "the reason is retryable");
    assert_eq!(profile.failed_signatures.len(), 1);
    assert!(
        !vm.jit_state_mut()
            .should_compile_now(id, &[val!(1), val!(2)])
    );
}

// Compiled code was never freed: every VM that compiled (one per run, pmap
// chunk and parallel branch) left its code pages behind.
#[test]
fn dropping_compiled_code_frees_its_memory() {
    let freed_before = CODE_MODULES_FREED.with(Cell::get);
    let mut vm = compiled_vm(DEPTH_SOURCE);
    assert_eq!(call(&mut vm, "::t/depth", &[val!(3)]), Ok(val!(3)));
    assert!(vm.jit_has_compiled_function(function_id(&vm, "::t/depth")));
    drop(vm);
    assert!(CODE_MODULES_FREED.with(Cell::get) > freed_before);
}

// A compiled lambda read its Dec constants from the lambda's synthetic
// program, which is dropped once the lambda compiles: later calls read
// freed memory (garbage amounts, or a panic in the arithmetic).
#[test]
fn a_compiled_lambda_owns_its_dec_constants() {
    let mut program = BytecodeProgram::new();
    let price = program.constants.len() as u32;
    program
        .constants
        .push(Constant::Val(Val::Dec(D256::from(5) / D256::from(2))));
    let lambda = LambdaInfo::from(crate::lang::bytecode::LambdaParts {
        parameters: vec![],
        instructions: vec![
            Instruction::LoadConst {
                dest: 0,
                constant: price,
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
    });
    let conf = val!({"jit": {"mode": "enabled", "threshold": 1}});
    let mut jit = JitRuntimeState::new(0, &conf);
    let (compiled, args) = jit
        .compiled_lambda(&program, &lambda, &[], &[], 0, CallNames::default())
        .expect("the lambda compiles")
        .expect("the lambda compiles at once");
    assert_eq!(compiled._dec_constants.len(), 1);
    // Reuse the memory the synthetic program freed.
    let churn: Vec<Vec<u8>> = (0..1000).map(|i| vec![0xAB; 16 + i % 64]).collect();
    for _ in 0..10 {
        assert_eq!(
            call_compiled_lambda(&compiled, &args),
            Ok(Some(Val::Dec(D256::from(5) / D256::from(2))))
        );
    }
    drop(churn);
}

// A panic in a helper (in hotlib or VM code it ran) can't unwind through
// compiled frames, so it aborted the process.
#[test]
fn a_helper_panic_is_held_until_the_compiled_code_returns() {
    let held = contain_helper_panic(|| 7, || panic!("helper failed"));
    assert_eq!(held, 7);
    // While it is held, no more of the program runs.
    let ran = Cell::new(false);
    let skipped = contain_helper_panic(
        || 8,
        || {
            ran.set(true);
            0
        },
    );
    assert_eq!(skipped, 8);
    assert!(!ran.get());
    let resumed = std::panic::catch_unwind(resume_helper_panic).expect_err("the panic goes on");
    assert_eq!(resumed.downcast_ref::<&str>(), Some(&"helper failed"));
    // Nothing is held any more.
    assert_eq!(contain_helper_panic(|| 9, || 1), 1);
    resume_helper_panic();
}

#[test]
fn a_panic_in_compiled_arithmetic_fails_the_call_without_aborting() {
    let source = r#"
::t ns

scale fn (x: Int, k: Int): Int { mul(x, k) }
"#;
    let mut vm = compiled_vm(source);
    assert_eq!(call(&mut vm, "::t/scale", &[val!(2), val!(3)]), Ok(val!(6)));
    let id = function_id(&vm, "::t/scale");
    let args = [val!(2), val!(3)];
    let compiled = vm
        .jit_state_mut()
        .compiled_function(id, &args)
        .expect("scale compiled");
    // A helper's panic, as hotlib code raises one.
    let held = contain_helper_panic(|| HALT_SENTINEL, || panic!("hotlib panicked"));
    assert_eq!(held, HALT_SENTINEL);
    let prev = set_jit_vm_ptr(&mut vm as *mut VirtualMachine);
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| compiled.call(&args)));
    set_jit_vm_ptr(prev);
    let payload = outcome.expect_err("the held panic goes on from the compiled call");
    assert_eq!(payload.downcast_ref::<&str>(), Some(&"hotlib panicked"));
}

// On a Linux AArch64 host that denies membarrier, finalizing compiled code
// panicked, failing every run that reached the JIT threshold.
#[test]
fn a_finalize_failure_declines_to_the_interpreter() {
    let mut vm = compiled_vm(DEPTH_SOURCE);
    FAIL_FINALIZE_FOR_TEST.with(|fail| fail.set(true));
    let results: Vec<_> = (0..3)
        .map(|n| call(&mut vm, "::t/depth", &[Val::Int(n)]))
        .collect();
    FAIL_FINALIZE_FOR_TEST.with(|fail| fail.set(false));
    assert_eq!(results, vec![Ok(val!(0)), Ok(val!(1)), Ok(val!(2))]);
    assert!(!vm.jit_has_compiled_function(function_id(&vm, "::t/depth")));
    let status = vm.jit_code_memory_status();
    assert_eq!(status.availability, JitAvailability::Unsupported);
    assert!(
        status
            .reason
            .as_deref()
            .is_some_and(|reason| reason.starts_with(FINALIZE_BAILOUT))
    );
    // Nothing more compiles on this VM.
    assert_eq!(call(&mut vm, "::t/depth", &[val!(4)]), Ok(val!(4)));
    assert!(!vm.jit_has_compiled_function(function_id(&vm, "::t/depth")));
}

// The JIT compiles functions only up to a size: a 5,000-arm match took
// 2 GB to compile.
#[test]
fn a_function_over_the_size_cap_is_interpreted() {
    let arms = MAX_JIT_FUNCTION_INSTRUCTIONS / 4;
    let mut source = String::from("::t ns\n\npick fn (n: Int): Int {\n    cond {\n");
    for arm in 0..arms {
        source.push_str(&format!("        eq(n, {arm}) => {{ {arm} }}\n"));
    }
    source.push_str("        => { -1 }\n    }\n}\n");
    let mut vm = compiled_vm(&source);
    let id = function_id(&vm, "::t/pick");
    assert!(vm.program.functions[id as usize].instructions.len() > MAX_JIT_FUNCTION_INSTRUCTIONS);
    let last = arms as i64 - 1;
    assert_eq!(
        call(&mut vm, "::t/pick", &[Val::Int(last)]),
        Ok(Val::Int(last))
    );
    assert!(!vm.jit_has_compiled_function(id));
    assert!(vm.jit_function_profile(id).is_some_and(|p| p.do_not_jit));
}

/// One call event: its type, the function it names, and the flow a
/// `call:start` reports the call in (its type and branch, as `type/branch`).
type CallEvent = (String, String, String);

/// An emitter that keeps the call events it gets.
#[derive(Default)]
struct CallEvents(Mutex<Vec<CallEvent>>);

impl EngineEventEmitter for CallEvents {
    fn emit(&self, event: EngineEvent) {
        if event.event_type.starts_with("call:") {
            let text = |val: Option<Val>| match val {
                Some(Val::Str(text)) => text.to_string(),
                _ => String::new(),
            };
            let function = text(event.event_data.get("function_name"));
            let flow = match event.event_data.get("flow") {
                Some(flow @ Val::Map(_)) => {
                    format!("{}/{}", text(flow.get("type")), text(flow.get("branch")))
                }
                _ => String::new(),
            };
            self.0
                .lock()
                .expect("events lock")
                .push((event.event_type, function, flow));
        }
    }
}

impl CallEvents {
    fn count(&self, event_type: &str, function: Option<&str>) -> usize {
        self.0
            .lock()
            .expect("events lock")
            .iter()
            .filter(|(kind, name, _)| kind == event_type && function.is_none_or(|f| name == f))
            .count()
    }

    fn all(&self) -> Vec<CallEvent> {
        self.0.lock().expect("events lock").clone()
    }
}

fn trace(vm: &mut VirtualMachine) -> Arc<CallEvents> {
    let events = Arc::new(CallEvents::default());
    vm.set_emitter(Arc::clone(&events) as Arc<dyn EngineEventEmitter>);
    vm.set_execution_context(ExecutionContext::new(
        uuid::Uuid::now_v7(),
        uuid::Uuid::now_v7(),
        crate::db::run::RunType::Run.as_id(),
        None,
        None,
        None,
        None,
    ));
    events
}

// Compiled calls emitted no call events, so a function's calls vanished
// from the recorded run once it compiled.
#[test]
fn compiled_calls_are_traced_like_interpreted_ones() {
    let source = r#"
::t ns

inc fn (x: Int): Int { add(x, 1) }

down fn (n: Int): Int {
    cond {
        eq(n, 0) => { inc(0) }
        => { add(1, down(sub(n, 1))) }
    }
}

count fn (n: Int): Int {
    cond {
        eq(n, 0) => { inc(0) }
        => { count(sub(n, 1)) }
    }
}
"#;
    let traced = |jit: Val| {
        let mut vm = source_vm(source, jit);
        let events = trace(&mut vm);
        for x in 0..5 {
            assert_eq!(
                call(&mut vm, "::t/inc", &[Val::Int(x)]),
                Ok(Val::Int(x + 1))
            );
        }
        assert_eq!(call(&mut vm, "::t/down", &[val!(4)]), Ok(val!(5)));
        // A self tail call leaves its cond each time round.
        assert_eq!(call(&mut vm, "::t/count", &[val!(3)]), Ok(val!(1)));
        for name in ["::t/inc", "::t/down", "::t/count"] {
            assert_eq!(
                vm.jit_has_compiled_function(function_id(&vm, name)),
                vm.jit_config().is_enabled(),
                "{name}"
            );
        }
        assert_eq!(vm.flow_context_depth(), 0, "every flow is closed");
        events.all()
    };
    let interpreted = traced(val!({"mode": "disabled"}));
    let compiled = traced(val!({"mode": "enabled", "threshold": 1}));
    assert_eq!(compiled, interpreted);
    let starts = |name: &str| {
        interpreted
            .iter()
            .filter(|(kind, function, _)| kind == "call:start" && function == name)
            .count()
    };
    assert_eq!(
        [
            starts("::t/inc"),
            starts("::t/down"),
            starts("::t/count"),
            starts("<cond>")
        ],
        [7, 5, 1, 9]
    );
    // The call `down` makes in its cond's first branch reports the branch.
    assert!(
        interpreted
            .iter()
            .any(|(_, function, flow)| function == "::t/inc"
                && flow.starts_with("cond/")
                && flow.len() > 5),
        "{interpreted:?}"
    );

    // A self-call that compiled code makes natively when calls aren't
    // traced goes through the VM when they are, so each call is traced.
    let fib_source = r#"
::t ns

fib fn cond (n: Int): Int {
    ::hot::cmp/lte(n, 1) => { n }
    => { ::hot::math/add(::t/fib(::hot::math/sub(n, 1)), ::t/fib(::hot::math/sub(n, 2))) }
}
"#;
    let mut untraced =
        source_vm_compiled(fib_source, val!({"mode": "enabled", "threshold": 1}), true);
    assert_eq!(call(&mut untraced, "::t/fib", &[val!(5)]), Ok(val!(5)));
    let fib = function_id(&untraced, "::t/fib");
    assert_eq!(
        untraced.jit_state_mut().compiled_result_kinds(fib),
        vec![JitValueKind::Int],
        "fib calls itself natively"
    );
    let fib_calls = |jit: Val| {
        let mut vm = source_vm_compiled(fib_source, jit, true);
        let events = trace(&mut vm);
        assert_eq!(call(&mut vm, "::t/fib", &[val!(5)]), Ok(val!(5)));
        assert_eq!(call(&mut vm, "::t/fib", &[val!(6)]), Ok(val!(8)));
        assert_eq!(
            vm.jit_has_compiled_function(fib),
            vm.jit_config().is_enabled()
        );
        events.count("call:start", Some("::t/fib"))
    };
    // fib(5) makes 15 calls, fib(6) 25.
    assert_eq!(fib_calls(val!({"mode": "disabled"})), 40);
    assert_eq!(fib_calls(val!({"mode": "enabled", "threshold": 1})), 40);
}

/// An emitter that records a run's first `max` calls, as the database's does,
/// and says how many the run made after them.
struct CappedEvents {
    events: CallEvents,
    max: usize,
    /// The recorded calls that haven't stopped, how many were recorded, and
    /// how many came after them.
    calls: Mutex<(AHashSet<String>, usize, u64)>,
    cap: Arc<CallCap>,
}

impl EngineEventEmitter for CappedEvents {
    fn emit(&self, event: EngineEvent) {
        let Some(Val::Str(id)) = event.event_data.get("call_id") else {
            return;
        };
        let mut calls = self.calls.lock().expect("calls lock");
        let (open, recorded, unrecorded) = &mut *calls;
        if event.event_type == "call:start" {
            if *recorded == self.max {
                *unrecorded += 1;
                self.cap.pass();
                return;
            }
            *recorded += 1;
            open.insert(id.to_string());
        } else if !open.remove(&*id) {
            return;
        }
        self.events.emit(event);
    }

    fn call_cap(&self, _run_id: uuid::Uuid) -> Option<Arc<CallCap>> {
        Some(Arc::clone(&self.cap))
    }
}

impl CappedEvents {
    fn trace(vm: &mut VirtualMachine, max: usize) -> Arc<Self> {
        trace(vm);
        let emitter = Arc::new(Self {
            events: CallEvents::default(),
            max,
            calls: Mutex::default(),
            cap: Arc::default(),
        });
        vm.set_emitter(Arc::clone(&emitter) as Arc<dyn EngineEventEmitter>);
        emitter
    }

    /// The calls whose events the VM built past the cap.
    fn built_unrecorded(&self) -> u64 {
        self.calls.lock().expect("calls lock").2
    }

    fn untraced(&self) -> u64 {
        self.built_unrecorded() + self.cap.counted()
    }
}

/// Past its cap a run only counts its calls, in the interpreter and in
/// compiled code, which then calls itself natively. The count is of the same
/// calls that recording them all finds.
#[test]
fn a_run_past_its_cap_counts_the_calls_it_would_have_recorded() {
    let source = r#"
::t ns

fib fn cond (n: Int): Int {
    ::hot::cmp/lte(n, 1) => { n }
    => { ::hot::math/add(::t/fib(::hot::math/sub(n, 1)), ::t/fib(::hot::math/sub(n, 2))) }
}

down fn (n: Int): Int {
    cond {
        ::hot::cmp/eq(n, 0) => { ::t/fib(3) }
        => { ::hot::math/add(1, ::t/down(::hot::math/sub(n, 1))) }
    }
}

// Calls itself natively with an argument that has to go through the VM too.
text fn (n: Int, s: Any): Any {
    cond {
        ::hot::cmp/eq(n, 0) => { s }
        => { ::t/text(::hot::math/sub(n, 1), ::t/text(0, s)) }
    }
}

count fn (n: Int): Int {
    cond {
        ::hot::cmp/eq(n, 0) => { ::t/fib(2) }
        => { ::t/count(::hot::math/sub(n, 1)) }
    }
}
"#;
    let run = |vm: &mut VirtualMachine| {
        for (name, args, result) in [
            ("::t/fib", vec![val!(9)], val!(34)),
            ("::t/down", vec![val!(6)], val!(8)),
            ("::t/text", vec![val!(4), val!("x")], val!("x")),
            ("::t/count", vec![val!(5)], val!(1)),
            ("::t/fib", vec![val!(7)], val!(13)),
        ] {
            assert_eq!(call(vm, name, &args), Ok(result), "{name}");
        }
        assert_eq!(vm.flow_context_depth(), 0, "every flow is closed");
    };
    for jit in [
        val!({"mode": "disabled"}),
        val!({"mode": "enabled", "threshold": 1}),
        val!({"mode": "enabled", "threshold": 20}),
    ] {
        let mut vm = source_vm_compiled(source, jit.clone(), true);
        let events = trace(&mut vm);
        run(&mut vm);
        let all = events.all();
        let starts = events.count("call:start", None);
        assert!(starts > 250, "{starts}");

        for max in [1, 2, 7, 40, 150, starts - 1, starts, starts + 1] {
            let mut vm = source_vm_compiled(source, jit.clone(), true);
            let capped = CappedEvents::trace(&mut vm, max);
            run(&mut vm);
            let what = format!("{jit:?}, max {max}");
            let recorded = capped.events.count("call:start", None);
            assert_eq!(recorded, starts.min(max), "{what}");
            assert_eq!(capped.events.count("call:stop", None), recorded, "{what}");
            assert_eq!(recorded as u64 + capped.untraced(), starts as u64, "{what}");
            assert_eq!(
                capped.built_unrecorded(),
                u64::from(starts > max),
                "{what}: only the call that passes the cap builds events for nothing"
            );
            // The recorded calls are the run's first, as they were.
            let starts_of = |events: &[CallEvent]| {
                let starts = events.iter().filter(|(kind, ..)| kind == "call:start");
                starts.take(max).cloned().collect::<Vec<_>>()
            };
            assert_eq!(starts_of(&capped.events.all()), starts_of(&all), "{what}");
        }
    }

    let fib_kinds = |vm: &mut VirtualMachine| {
        let fib = function_id(vm, "::t/fib");
        vm.jit_state_mut().compiled_result_kinds(fib)
    };
    let mut vm = source_vm_compiled(source, val!({"mode": "enabled", "threshold": 1}), true);
    let capped = CappedEvents::trace(&mut vm, 5);
    assert_eq!(call(&mut vm, "::t/fib", &[val!(4)]), Ok(val!(3)));
    assert_eq!(call(&mut vm, "::t/fib", &[val!(4)]), Ok(val!(3)));
    assert_eq!(
        fib_kinds(&mut vm),
        vec![JitValueKind::Int],
        "fib calls itself natively past the cap"
    );
    // Each fib(4) makes 9 calls, which are two records: itself and its flow.
    assert_eq!(capped.untraced(), 2 * 18 - 5);

    // Another run on this VM records again.
    let next = CappedEvents::trace(&mut vm, 100);
    assert_eq!(call(&mut vm, "::t/fib", &[val!(4)]), Ok(val!(3)));
    assert_eq!(next.events.count("call:start", None), 18);
    assert_eq!(next.untraced(), 0);
    assert_eq!(capped.untraced(), 2 * 18 - 5);
}

/// Parallel branches run in VMs of their own, which count into one total.
#[test]
fn parallel_branches_past_the_cap_count_into_one_total() {
    let source = r#"
::t ns

fib fn cond (n: Int): Int {
    ::hot::cmp/lte(n, 1) => { n }
    => { ::hot::math/add(::t/fib(::hot::math/sub(n, 1)), ::t/fib(::hot::math/sub(n, 2))) }
}

spread fn parallel (n: Int): All<Map> {
    a ::t/fib(n)
    b ::t/fib(n)
    c ::t/fib(::hot::math/sub(n, 1))
    d ::t/fib(::hot::math/sub(n, 2))
}

all fn (n: Int): Any { ::t/spread(n) ::t/spread(n) }
"#;
    for jit in [
        val!({"mode": "disabled"}),
        val!({"mode": "enabled", "threshold": 1}),
    ] {
        let fib_sums = val!({"a": 144, "b": 144, "c": 89, "d": 55});
        let mut vm = source_vm(source, jit.clone());
        let events = trace(&mut vm);
        assert_eq!(call(&mut vm, "::t/all", &[val!(12)]), Ok(fib_sums.clone()));
        let starts = events.count("call:start", None);
        assert!(starts > 5000, "{starts}");
        for max in [1, 50, 1000, 2000] {
            let mut vm = source_vm(source, jit.clone());
            let capped = CappedEvents::trace(&mut vm, max);
            assert_eq!(call(&mut vm, "::t/all", &[val!(12)]), Ok(fib_sums.clone()));
            let recorded = capped.events.count("call:start", None);
            assert_eq!(recorded, max);
            assert_eq!(recorded as u64 + capped.untraced(), starts as u64);
        }
    }
}

/// A call refused for its depth never starts, so it isn't counted.
#[test]
fn a_refused_call_past_the_cap_is_not_counted() {
    let source = r#"
::t ns

sum fn (n: Int): Int {
    cond {
        ::hot::cmp/lte(n, 0) => { 0 }
        => { ::hot::math/add(1, ::t/sum(::hot::math/sub(n, 1))) }
    }
}
"#;
    // The run's calls, of which the first `max` are recorded.
    let calls = move |jit: Val, max: usize| {
        on_vm_thread(move || {
            let mut vm = source_vm_compiled(source, jit, true);
            let capped = CappedEvents::trace(&mut vm, max);
            assert_eq!(call(&mut vm, "::t/sum", &[val!(3)]), Ok(val!(3)));
            let deep = max_recursion_depth() as i64 + 10;
            let error = call(&mut vm, "::t/sum", &[Val::Int(deep)]).unwrap_err();
            assert!(error.contains("recursion limit reached"), "{error}");
            capped.events.count("call:start", None) as u64 + capped.untraced()
        })
    };
    let recorded = calls(val!({"mode": "disabled"}), usize::MAX);
    assert_eq!(calls(val!({"mode": "disabled"}), 1), recorded);
    assert_eq!(
        calls(val!({"mode": "enabled", "threshold": 1}), 1),
        recorded
    );
}

/// Where a call failed reads the same past the cap: its name, and its depth
/// below calls that compiled code made to itself.
#[test]
fn an_origin_past_the_cap_names_the_same_call() {
    let source = r#"
::t ns

sad fn (n: Int): Any { ::hot::exec/fail(n) }

climb fn (n: Int): Any {
    cond {
        ::hot::cmp/eq(n, 0) => { ::t/sad(n) }
        => { ::t/climb(::hot::math/sub(n, 1)) ::t/climb(::hot::math/sub(n, 1)) }
    }
}
"#;
    let origin = |jit: Val, max: usize| {
        let mut vm = source_vm(source, jit);
        CappedEvents::trace(&mut vm, max);
        let _ = call(&mut vm, "::t/climb", &[val!(6)]);
        let failure = vm.get_failure().expect("the run failed").data;
        let origin = failure.get("$origin").expect("a failure has an origin");
        let Some(Val::Str(id)) = origin.get("call_id") else {
            panic!("no call id: {origin:?}");
        };
        assert!(uuid::Uuid::parse_str(&id).is_ok_and(|id| !id.is_nil()));
        ["function", "static_scope", "call_depth"].map(|key| origin.get(key))
    };
    let recorded = origin(val!({"mode": "disabled"}), 1000);
    assert_eq!(recorded[0], Some(val!("::t/sad")));
    assert_eq!(recorded[2], Some(val!(7)));
    for jit in [
        val!({"mode": "disabled"}),
        val!({"mode": "enabled", "threshold": 1}),
    ] {
        for max in [1, 3, 1000] {
            assert_eq!(origin(jit.clone(), max), recorded, "{jit:?}, max {max}");
        }
    }
}

#[test]
fn profiling_counts_the_stable_signature_without_losing_others() {
    // The fast path counts a repeat of the stable signature apart from the
    // map; a different signature has to see those counts.
    let ints = [Val::Int(1), Val::Int(2)];
    let strs = [Val::from("a"), Val::from("b")];
    let mut profile = JitFunctionProfile::default();
    for _ in 0..5 {
        profile.record_call(&ints);
    }
    assert_eq!(profile.call_count, 5);
    assert_eq!(profile.stable_signature, Some(TypeSig::from_args(&ints)));
    for _ in 0..3 {
        profile.record_call(&strs);
    }
    assert_eq!(profile.call_count, 8);
    assert_eq!(
        profile.stable_signature,
        Some(TypeSig::from_args(&ints)),
        "five calls outweigh three"
    );
    for _ in 0..4 {
        profile.record_call(&strs);
    }
    assert_eq!(
        profile.stable_signature,
        Some(TypeSig::from_args(&strs)),
        "seven calls outweigh five"
    );
    assert!(TypeSig::from_args(&ints).matches_args(&ints));
    assert!(!TypeSig::from_args(&ints).matches_args(&strs));
    assert!(!TypeSig::from_args(&ints).matches_args(&ints[..1]));
}

/// Code compiled in one VM runs in another only where what it was compiled
/// on holds: a name it found unbound, and called as the core function, must
/// be unbound there too, and the two VMs must trace and fuse alike.
#[test]
fn shared_code_is_taken_only_where_its_facts_hold() {
    let program = BytecodeProgram::new();
    let core_functions = indexmap::IndexMap::new();
    let shadows =
        crate::lang::runtime::native_core::NativeCoreShadows::new(&program, &core_functions);
    let facts = ShareFacts {
        tracing: Some(CallTracing::Off),
        fusing: false,
        param_arrows: Box::new([ParamArrows::None]),
        unbound: Box::new([("::t".into(), "first".into())]),
    };
    let arrows = [ParamArrows::None];

    let unbound = indexmap::IndexMap::new();
    let names = CallNames::new(&unbound, &core_functions, &shadows).param_arrows(&arrows);
    assert!(facts.hold_for(&names));
    assert!(
        !facts.hold_for(&names.tracing(CallTracing::Recording)),
        "one VM traces its calls"
    );
    assert!(
        !facts.hold_for(&names.fusing(true)),
        "one VM fuses pipelines"
    );
    assert!(
        !facts.hold_for(&names.param_arrows(&[ParamArrows::FromAny])),
        "a conversion can reach the parameter here"
    );

    let mut bound = indexmap::IndexMap::new();
    bound.insert(
        "::t".to_string(),
        std::sync::Arc::new(indexmap::IndexMap::from([(
            "first".to_string(),
            Val::Int(1),
        )])),
    );
    let names = CallNames::new(&bound, &core_functions, &shadows).param_arrows(&arrows);
    assert!(
        !facts.hold_for(&names),
        "this VM's namespace binds the name"
    );
}

#[test]
fn jit_special_type_path_strings_match_interpreter_without_crashing() {
    // Regression test for C3: string literals matching primitive type paths
    // (::hot::type/Null, Int, Bool, Dec) are tagged as StringConst tokens in
    // JIT registers and must decode as their string values across eq, map/vec
    // literals, spreads, templates, dot-set, and core functions instead of
    // being dereferenced as OwnedVal pointers or returning wrong values.
    let source = r#"
::t ns

is-int-path fn (tp: Str): Bool { ::hot::cmp/eq(tp, "::hot::type/Int") }

exercise-loop fn (): Int {
    ::hot::coll/length(::hot::coll/filter(::hot::coll/range(0, 300), (i) {
        tp cond {
            ::hot::cmp/eq(::hot::math/mod(i, 2), 0) => { "::hot::type/Int" }
            => { "other" }
        }
        is-int-path(tp)
    }))
}

exercise-ops fn (x: Int): Map {
    t "::hot::type/Int"
    d "::hot::type/Dec"
    n "::hot::type/Null"
    b "::hot::type/Bool"
    dyn-map {"$type": t, "$val": x, d: n}
    dyn-vec [t, d, x]
    spread-vec [...dyn-vec, b]
    tmpl `${t}:${x}`
    upper ::hot::str/uppercase(d)
    associated ::hot::coll/assoc({v: x}, "t", t)
    ew ::hot::str/ends-with(t, "/Int")
    sw ::hot::str/starts-with(t, "::hot::type/")
    {
        dyn-map,
        dyn-vec,
        spread-vec,
        tmpl,
        upper,
        associated,
        ew,
        sw,
        is-int: ::hot::type/is-type(x, "::hot::type/Int"),
        is-null: ::hot::type/is-type(null, "::hot::type/Null"),
    }
}
"#;
    let run = |jit: Val| {
        let mut vm = source_vm(source, jit);
        let count = call(&mut vm, "::t/exercise-loop", &[]).expect("loop ok");
        let ops1 = call(&mut vm, "::t/exercise-ops", &[Val::Int(2)]).expect("ops 1 ok");
        let ops2 = call(&mut vm, "::t/exercise-ops", &[Val::Int(2)]).expect("ops 2 ok");
        assert_eq!(ops1, ops2);
        (count, ops2)
    };
    let interpreted = run(val!({"mode": "disabled"}));
    let compiled = run(val!({"mode": "enabled", "threshold": 1}));
    assert_eq!(compiled.0, Val::Int(150));
    assert_eq!(compiled, interpreted);
}

#[test]
fn jit_lambda_calling_local_function_does_not_move_outer_binding_prematurely() {
    // Regression test for H2: moves.rs must not move an outer variable on its
    // last direct load when a nested lambda invokes a local function that reads
    // that outer variable from the outer frame.
    let source = r#"
::t ns

run-it fn (n: Int): Map {
    xs [1, 2, n]
    read-xs fn (): Int { ::hot::coll/length(xs) }
    f () { read-xs() }
    first-copy ::hot::coll/assoc({a: 1}, "items", xs)
    {len: f(), items: first-copy.items}
}
"#;
    let run = |jit: Val| {
        let mut vm = source_vm(source, jit);
        let first = call(&mut vm, "::t/run-it", &[Val::Int(3)]).expect("first ok");
        let second = call(&mut vm, "::t/run-it", &[Val::Int(4)]).expect("second ok");
        (first, second)
    };
    let interpreted = run(val!({"mode": "disabled"}));
    let compiled = run(val!({"mode": "enabled", "threshold": 1}));
    assert_eq!(compiled, interpreted);
}

#[test]
fn jit_make_map_invalid_key_halts_like_interpreter() {
    // Regression test for H3: MakeMap with an invalid key (e.g. a Map or Vec
    // exceeding key shape constraints) must halt like the interpreter.
    let source = r#"
::t ns

bad-map fn (x: Int): Map {
    k ok(x)
    {k: x, other: [x, 2]}
}
"#;
    let run = |jit: Val| {
        let mut vm = source_vm(source, jit);
        let first = call(&mut vm, "::t/bad-map", &[Val::Int(1)]);
        let second = call(&mut vm, "::t/bad-map", &[Val::Int(2)]);
        (first.is_err(), second.is_err())
    };
    let interpreted = run(val!({"mode": "disabled"}));
    let compiled = run(val!({"mode": "enabled", "threshold": 1}));
    assert_eq!(interpreted, (true, true));
    assert_eq!(compiled, interpreted);
}

/// A core `if`, as the standard library declares it, for sources that use
/// one unqualified.
const IF_PRELUDE: &str = r#"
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

// A constructor that halted (a nested field constructor calling a missing
// function) gave compiled code an Err value, which it went on with.
#[test]
fn a_halt_in_a_compiled_constructor_halts() {
    let source = format!(
        r#"{IF_PRELUDE}
::t ns

Inner type {{ v: Int }}
Inner type fn (data: Map): Inner {{
    if(::hot::cmp/gt(data.v, 0), Inner({{v: data.v}}), no-such-fn(1))
}}
Outer type {{ inner: Inner }}

build fn (v: Int): Any {{
    r Outer({{inner: {{v: v}}}})
    if(::hot::type/is-err(r), "got Err value", "ok")
}}
"#
    );
    let run = |jit: Val| {
        let mut vm = source_vm(&source, jit);
        // The constructor's ok call compiles `build`; the halt ends the run.
        let built = call(&mut vm, "::t/build", &[Val::Int(1)]);
        let halted = call(&mut vm, "::t/build", &[Val::Int(0)]);
        let compiled = vm.jit_has_compiled_function(function_id(&vm, "::t/build"));
        (built, halted, compiled)
    };
    let (built, halted, _) = run(val!({"mode": "disabled"}));
    assert_eq!(built, Ok(val!("ok")));
    assert!(
        halted.as_ref().is_err_and(|err| err.contains("no-such-fn")),
        "{halted:?}"
    );
    assert_eq!(
        run(val!({"mode": "enabled", "threshold": 1})),
        (built, halted, true)
    );
}

// A self call in compiled code passed an Ok as it was, where the interpreter
// unwraps it, and an Err halted without naming the parameter it was passed
// to, or not at all: the loop went on with it.
#[test]
fn compiled_self_calls_prepare_their_arguments() {
    let source = format!(
        r#"{IF_PRELUDE}
::t ns

wrap fn (k: Int): Any {{
    if(::hot::cmp/eq(k, 0), ::hot::type/ok([7]), ::hot::type/err("boom"))
}}

tail-vec fn (n: Int, s: Vec, k: Int): Any {{
    e wrap(k)
    if(::hot::cmp/lt(n, 2), [s], tail-vec(::hot::math/sub(n, 1), e, k))
}}

nested-vec fn (n: Int, s: Vec, k: Int): Any {{
    e wrap(k)
    if(::hot::cmp/lt(n, 2), s, [nested-vec(::hot::math/sub(n, 1), e, k)])
}}

tail-int fn (n: Int, s: Int): Any {{
    e wrap(1)
    if(::hot::cmp/lt(n, 2), s, tail-int(::hot::math/sub(n, 1), e))
}}
"#
    );
    let calls: Vec<(&str, Vec<Val>)> = vec![
        ("::t/tail-vec", vec![val!(3), val!([1]), val!(0)]),
        ("::t/nested-vec", vec![val!(3), val!([1]), val!(0)]),
        ("::t/tail-vec", vec![val!(3), val!([1]), val!(1)]),
        ("::t/nested-vec", vec![val!(3), val!([1]), val!(1)]),
        ("::t/tail-int", vec![val!(3), val!(1)]),
    ];
    // A VM per call: a halt ends its run, which keeps the failure.
    let run = |jit: Val| {
        calls
            .iter()
            .map(|(name, args)| {
                let mut vm = source_vm(&source, jit.clone());
                let result = call(&mut vm, name, args);
                (result, vm.jit_has_compiled_function(function_id(&vm, name)))
            })
            .collect::<Vec<_>>()
    };
    let interpreted = run(val!({"mode": "disabled"}));
    assert_eq!(interpreted[0].0, Ok(val!([[7]])));
    assert_eq!(interpreted[1].0, Ok(val!([[[7]]])));
    for (result, _) in &interpreted[2..] {
        assert!(
            result
                .as_ref()
                .is_err_and(|err| err.contains("boom (an Err passed to parameter `s`")),
            "{result:?}"
        );
    }
    let compiled = run(val!({"mode": "enabled", "threshold": 1}));
    for (((name, _), (expected, _)), (actual, was_compiled)) in
        calls.iter().zip(&interpreted).zip(&compiled)
    {
        assert_eq!(actual, expected, "{name}");
        assert!(was_compiled, "{name} compiles");
    }
}

// A type declared again (a REPL input redefining it) adds a second entry to
// the constraint table, and the VM reads the last one: the JIT read the
// first, so it could keep a raw kind the new declaration converts.
#[test]
fn a_redeclared_constraint_type_reads_its_last_spec() {
    let mut program = BytecodeProgram::new();
    program
        .constants
        .push(Constant::Val(val!({"kind": "base", "type": "Dec"})));
    program
        .constants
        .push(Constant::Val(val!({"kind": "base", "type": "Int"})));
    program.constraint_types = vec![("::t/Count".to_string(), 0), ("::t/Count".to_string(), 1)];
    let named = val!({"kind": "named", "type": "::t/Count"});
    assert!(spec_keeps_raw_kind(&program, &named, RawKind::Int, 0));
    assert!(!spec_keeps_raw_kind(&program, &named, RawKind::Dec, 0));
}

// A compiled call to a function none of whose overloads takes its arguments
// never ran the callee, so a proof a `ProvenArgs` set for it must not wait
// for a later call of that function.
#[test]
fn a_call_no_overload_takes_spends_its_proof() {
    let source = r#"
::t ns

Left type { l: Int }
Right type { r: Int }
f fn (a: Left): Int { 1 }
f fn (a: Right): Int { 2 }
"#;
    let mut vm = source_vm(source, val!({"mode": "enabled", "threshold": 1}));
    let id = function_id(&vm, "::t/f");
    vm.pending_proven = Some((id, 1));
    let arg = new_owned_val(val!("text"));
    let args = [HELPER_VAL_KIND_OWNED, arg];
    let prev = set_jit_vm_ptr(&mut vm as *mut VirtualMachine);
    let result = unsafe { hot_jit_call_vm_body(i64::from(id), args.as_ptr(), 1) };
    set_jit_vm_ptr(prev);
    let failure = if result != HALT_SENTINEL && result != 0 {
        let value = unsafe { &*(result as *const Val) }.to_string();
        unsafe { hot_jit_drop_owned_val(result) };
        value
    } else {
        vm.get_failure()
            .map(|failure| failure.msg)
            .unwrap_or_default()
    };
    unsafe {
        hot_jit_drop_owned_val(arg);
    }
    assert!(failure.contains("No overload"), "{failure}");
    assert_eq!(vm.pending_proven, None, "the failed call spent its proof");
}

// A call by name to a function with both a fixed overload and one with a
// rest parameter that take its arguments reaches the fixed one, as the
// interpreter's lookup by name does, whichever is declared first.
#[test]
fn a_call_by_name_prefers_the_overload_of_its_exact_arity() {
    for source in [
        "::t ns\nf fn (a: Int, ...rest: Any): Str { \"rest\" }\nf fn (a: Int): Str { \"fixed\" }\n",
        "::t ns\nf fn (a: Int): Str { \"fixed\" }\nf fn (a: Int, ...rest: Any): Str { \"rest\" }\n",
    ] {
        let mut vm = interpreted_vm(source);
        let interpreted = vm
            .execute_function_call_by_name("::t/f", &[val!(1)])
            .map_err(|err| err.to_string());
        assert_eq!(interpreted, Ok(val!("fixed")), "{source}");
        let picked = find_function_exact(&vm.program, "::t/f", Some(1)).expect("f resolves");
        assert!(!vm.program.functions[picked].is_variadic, "{source}");
        // Two arguments only the rest overload takes.
        let picked = find_function_exact(&vm.program, "::t/f", Some(2)).expect("f resolves");
        assert!(vm.program.functions[picked].is_variadic, "{source}");
    }
}

/// `::hot::bool/if` as hot-std declares it, whose branches compiled code
/// inlines.
const LAZY_IF_PRELUDE: &str = r#"
::hot::bool ns

if
meta { core: true }
fn cond (pred: Any, lazy then: Any, lazy else: Any): Any {
    pred => { do then }
    => { do else }
}
"#;

/// Functions whose branches make, keep, return and drop values, and halt
/// among them. Each takes a number and a value it holds on to.
const HOLDING_SOURCE: &str = r#"
::t ns

piped fn (n: Int, v: Any): Any {
    ::hot::cmp/gt(n, 0) |> if([v, v], [v])
}

nested fn (n: Int, v: Any): Any {
    x [v, n]
    if(::hot::cmp/gt(n, 3), [x, v], if(::hot::cmp/gt(n, 1), x, n))
}

grow fn (n: Int, v: Any, seen: Vec): Any {
    if(::hot::cmp/lt(n, 1),
        if(::hot::cmp/gt(::hot::coll/length(seen), 3), seen, 0),
        grow(::hot::math/sub(n, 1), v, [...seen, v]))
}

grown fn (n: Int, v: Any): Any { grow(n, v, []) }

depth fn (n: Int, v: Any): Any {
    kept [v]
    if(::hot::cmp/lt(n, 1), kept, serial {
        below depth(::hot::math/sub(n, 1), kept)
        [below, kept]
    })
}

halting fn (n: Int, v: Any): Any {
    a [v]
    b [a, ::hot::math/add(n, 1)]
    if(::hot::cmp/gt(n, 3), [b, no-such-fn(a)], if(::hot::cmp/gt(n, 1), b, a))
}

bindings fn (n: Int, v: Any): Any {
    a [v]
    b a
    c [...b, n]
    d {left: c, right: b}
    cond {
        ::hot::cmp/gt(n, 3) => { [d, a] }
        ::hot::cmp/gt(n, 1) => { d.left }
        => { a }
    }
}

fields fn (n: Int, v: Any): Any {
    d {left: [v], right: [v, n]}
    cond {
        ::hot::cmp/eq(d.left, d.right) => { n }
        ::hot::cmp/eq(d.right, d.left) => { d }
        => { d.left }
    }
}

writes fn (n: Int, v: Any): Any {
    d {items: [v], box: {list: [v]}}
    e d
    d.items[] v
    d.box.list[] d.items
    d.box.list[n] v
    cond {
        ::hot::cmp/gt(n, 1) => {
            d.items[] e
            d.name v
            d
        }
        => { [e, d.box] }
    }
}

rebound fn (n: Int, v: Any): Any {
    kept v
    v ::hot::math/add(n, 1)
    pair [kept, v]
    v [v, pair]
    last-pair v
    v ::hot::math/mul(n, 2)
    [v, last-pair]
}

carry fn cond (n: Int, d: Int, v: Any, row: Vec): Any {
    ::hot::cmp/gt(n, 0) => {
        old row[0]
        best d
        best if(::hot::cmp/lt(::hot::math/add(old, 1), best), ::hot::math/add(old, 1), best)
        d old
        kept v
        v best
        row [::hot::math/add(d, v), kept]
        v [kept, v]
        n ::hot::math/sub(n, 1)
        carry(n, d, v, row)
    }
    => { [d, v, row] }
}

carried fn (n: Int, v: Any): Any { carry(n, 1, v, [n, v]) }

rebound-arm fn (n: Int, v: Any): Any {
    x n
    cond {
        ::hot::cmp/gt(n, 3) => {
            x [v, x]
            y x
            x 1
            [x, y]
        }
        ::hot::cmp/gt(n, 1) => {
            x 2
            x [x, v]
            x
        }
        => { [x, v] }
    }
}
"#;

// A body whose exits hold a lot shares the code that releases it, and in any
// other each exit has its own. Either way a call gives the interpreter's
// result or failure, and releases every value it held.
#[test]
fn compiled_exits_release_what_they_hold() {
    let source = format!("{LAZY_IF_PRELUDE}{HOLDING_SOURCE}");
    let names = [
        "::t/piped",
        "::t/nested",
        "::t/grown",
        "::t/depth",
        "::t/halting",
        "::t/bindings",
        "::t/fields",
        "::t/writes",
        "::t/rebound",
        "::t/carried",
        "::t/rebound-arm",
    ];
    let held: Arc<str> = Arc::from("held");
    let run = |jit: Val, name: &str, n: i64| {
        let mut vm = source_vm(&source, jit);
        let args = [Val::Int(n), Val::from(Arc::clone(&held))];
        // A halt ends the VM's run, so what comes before it doesn't.
        for _ in 0..5 {
            call(&mut vm, name, &[Val::Int(2), args[1].clone()]).expect("no halt at 2");
        }
        let result = call(&mut vm, name, &args);
        let compiled = vm.jit_has_compiled_function(function_id(&vm, name));
        (result.map(|value| format!("{value:?}")), compiled)
    };
    for inline_releases in [0, usize::MAX] {
        MAX_INLINE_RELEASES_FOR_TEST.with(|max| max.set(inline_releases));
        for name in names {
            for n in [0, 2, 5] {
                let (expected, _) = run(val!({"mode": "disabled"}), name, n);
                let (actual, compiled) = run(val!({"mode": "enabled", "threshold": 1}), name, n);
                assert_eq!(
                    actual, expected,
                    "{name}({n}), up to {inline_releases} inline releases"
                );
                assert!(compiled, "{name} compiles");
                assert_eq!(
                    Arc::strong_count(&held),
                    1,
                    "{name}({n}) releases what it held, up to {inline_releases} inline releases"
                );
            }
        }
    }
    MAX_INLINE_RELEASES_FOR_TEST.with(|max| max.set(MAX_INLINE_RELEASES));
}

// A name bound over with a value of another kind, such as an Int by a call's
// result, kept the function interpreted: every loop that carries one was.
#[test]
fn a_loop_that_binds_a_name_over_with_another_kind_compiles() {
    let source = format!("{LAZY_IF_PRELUDE}{HOLDING_SOURCE}");
    let mut vm = compiled_vm(&source);
    let args = [val!(5), val!(1), val!("v"), val!([3, 4])];
    let expected = call(&mut interpreted_vm(&source), "::t/carry", &args);
    assert_eq!(call(&mut vm, "::t/carry", &args), expected);
    assert!(expected.is_ok());
    assert!(vm.jit_has_compiled_function(function_id(&vm, "::t/carry")));
}

// Every exit of a function released everything it might hold in code of its
// own, so the code grew with the square of the function's length: one of 400
// calls took 16 seconds to compile.
#[test]
fn compiled_code_grows_with_the_function() {
    let emitted = |calls: usize| {
        let lines: String = (0..calls)
            .map(|i| format!("    v{i} [make(n), {i}]\n"))
            .collect();
        let mut vm = compiled_vm(&format!(
            "::t ns\n\nmake fn (n: Int): Vec {{ [n] }}\n\nlong fn (n: Int): Vec {{\n{lines}    [v0, n]\n}}\n"
        ));
        assert_eq!(
            call(&mut vm, "::t/long", &[val!(1)]),
            Ok(val!([[[1], 0], 1]))
        );
        assert!(vm.jit_has_compiled_function(function_id(&vm, "::t/long")));
        EMITTED_IR_FOR_TEST.with(Cell::get)
    };
    let (short, long) = (emitted(75), emitted(300));
    assert!(
        long < short * 5,
        "four times the calls emitted {long} IR instructions, not about four times {short}"
    );
}

// A signature the compile refuses doesn't keep the function's others from
// compiling: the Null a tree's leaves pass comes before its nodes' Maps.
#[test]
fn a_leaf_signature_does_not_stop_the_others() {
    let source = format!(
        r#"{LAZY_IF_PRELUDE}
::t ns

sum fn (t: Any): Any {{
    if(::hot::type/is-null(t), 0, ::hot::math/add(t.v, ::hot::math/add(sum(t.l), sum(t.r))))
}}
"#
    );
    let mut vm = source_vm(&source, val!({"mode": "enabled", "threshold": 3}));
    let leaf = val!({"v": 1, "l": Val::Null, "r": Val::Null});
    let tree = val!({"v": 2, "l": leaf.clone(), "r": leaf.clone()});
    for _ in 0..20 {
        assert_eq!(
            call(&mut vm, "::t/sum", std::slice::from_ref(&tree)),
            Ok(val!(4))
        );
    }
    let id = function_id(&vm, "::t/sum");
    assert!(
        vm.jit_state_mut().compiled_function(id, &[tree]).is_some(),
        "the function compiles for a tree"
    );
}

// A compiled call by name on an Err halts with the interpreter's message,
// which names a hot-std function and the argument, not its parameter.
#[test]
fn a_compiled_call_by_name_halts_with_the_interpreters_message() {
    let source = "::hot::coll ns

first meta {core: true} fn (coll: Vec): Any { coll }

::t ns

of-first fn (e: Result): Any { first(e) }

in-a-list fn (e: Result): Any { [first(e), 1] }
";
    let bad = Val::err(val!("bad"));
    for name in ["::t/of-first", "::t/in-a-list"] {
        let expected = call(
            &mut interpreted_vm(source),
            name,
            std::slice::from_ref(&bad),
        );
        let mut vm = compiled_vm(source);
        let first = call(&mut vm, name, std::slice::from_ref(&bad));
        assert!(vm.jit_has_compiled_function(function_id(&vm, name)));
        let message = expected.clone().expect_err("the call halts");
        assert!(
            message.contains("argument 1 of ::hot::coll/first"),
            "{message}"
        );
        assert_eq!(first, expected, "{name}");
    }
}

// Compiled code tells the VM how deep it is, so what it calls counts from
// there toward the recursion limit, as interpreted.
#[test]
fn a_call_out_of_compiled_code_keeps_the_depth() {
    let source = format!(
        r#"{LAZY_IF_PRELUDE}
::t ns

down fn (n: Int): Any {{ if(::hot::cmp/lte(n, 0), up(3000), [down(::hot::math/sub(n, 1))]) }}

up fn (n: Int): Any {{ if(::hot::cmp/lte(n, 0), 0, [up(::hot::math/sub(n, 1))]) }}
"#
    );
    for (n, fits) in [(500, true), (2000, false)] {
        let source = source.clone();
        let (interpreted, compiled) = on_vm_thread(move || {
            let run = |vm: &mut VirtualMachine| {
                call(vm, "::t/down", &[Val::Int(1)]).expect("a shallow call");
                call(vm, "::t/down", &[Val::Int(n)]).map(|_| ())
            };
            (
                run(&mut interpreted_vm(&source)),
                run(&mut compiled_vm(&source)),
            )
        });
        assert_eq!(interpreted.is_ok(), fits, "{interpreted:?}");
        assert_eq!(compiled, interpreted, "down({n})");
    }
}

/// An emitter that panics when `::t/bad` is called, and says how often
/// `::t/good` was.
#[derive(Default)]
struct PanicsOnBad(CallEvents);

impl EngineEventEmitter for PanicsOnBad {
    fn emit(&self, event: EngineEvent) {
        let is_bad = event.event_type == "call:start"
            && event.event_data.get("function_name") == Some(val!("::t/bad"));
        assert!(!is_bad, "emitting failed");
        self.0.emit(event);
    }
}

/// A panic can leave a thread's own state half-changed, so no other branch
/// runs on it, and the flow fails whether or not a thread is left for them.
#[test]
fn a_thread_whose_branch_panicked_starts_no_other() {
    let source = r#"
::t ns

bad fn (n: Int): Int { n }
good fn (n: Int): Int { n }

both fn parallel (n: Int): All<Map> {
    a ::t/bad(n)
    b ::t/good(n)
    c ::t/good(n)
    d ::t/good(n)
}

all-bad fn parallel (n: Int): All<Map> {
    a ::t/bad(n)
    b ::t/bad(n)
    c ::t/bad(n)
}
"#;
    for jit in [
        val!({"mode": "disabled"}),
        val!({"mode": "enabled", "threshold": 1}),
    ] {
        for threads in [1, 2] {
            let conf = val!({"jit": jit.clone(), "engine": {"threads": threads}});
            let mut vm = configured_vm(source, conf, true);
            trace(&mut vm);
            let emitter = Arc::new(PanicsOnBad::default());
            vm.set_emitter(Arc::clone(&emitter) as Arc<dyn EngineEventEmitter>);
            let error = call(&mut vm, "::t/both", &[val!(1)]).expect_err("a branch panicked");
            assert!(error.contains("'a' panicked"), "{error}");
            let started = emitter.0.count("call:start", Some("::t/good"));
            assert_eq!(started, if threads == 1 { 0 } else { 3 }, "{jit:?}");
            let error = call(&mut vm, "::t/all-bad", &[val!(1)]).expect_err("they all did");
            assert!(error.contains("panicked"), "{error}");
        }
    }
}
