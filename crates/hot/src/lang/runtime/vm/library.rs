//! A run whose program was compiled without the hot-std functions it doesn't
//! name (see `compiler::reach`) compiles them when it looks one up by a name
//! made as it runs, and goes on with a program that has them.

use super::VirtualMachine;
use crate::lang::compiler::reach;
use crate::lang::runtime::jit::VM_THREAD_STACK_SIZE;
use std::sync::Arc;

impl VirtualMachine {
    /// Make sure this VM's program has the functions `name` may name, before
    /// it is looked up. Every lookup of a name that a value holds starts
    /// here: a function that was left out is otherwise taken for one that
    /// doesn't exist, or for the native of its name.
    #[inline]
    pub(crate) fn ready_to_look_up(&mut self, name: &str) {
        if !self.program.left_out.is_empty() && self.is_left_out(name) {
            self.run_whole_program();
        }
    }

    /// Whether the program was compiled without the functions `name` may name.
    pub(super) fn is_left_out(&self, name: &str) -> bool {
        self.program.left_out.contains(reach::last_segment(name))
    }

    /// Whether what the program was compiled without can still be compiled.
    /// It can't without a syntax tree, or once that has failed: a function
    /// that was left out is then one that isn't found.
    pub(super) fn can_run_whole_program(&self) -> bool {
        self.hot_ast.is_some() && !self.program.whole.has_failed()
    }

    /// Make sure this VM's program has what a closure it is about to run was
    /// compiled with: another VM of the run may have made the closure, with
    /// all of hot-std.
    #[inline]
    pub(crate) fn ready_to_run_closure(&mut self) {
        if !self.program.left_out.is_empty() && self.program.whole.is_compiled() {
            self.run_whole_program();
        }
    }

    /// Go on with the program compiled with all of hot-std. Its functions,
    /// constants and lambdas start with the ones of the program so far, so
    /// what is running, and what this VM knows by their ids, stays right.
    #[cold]
    fn run_whole_program(&mut self) {
        let Some(hot_ast) = self.hot_ast.clone() else {
            return;
        };
        let compile = || {
            let _phase = crate::lang::phase_timing::phase("compile-left-out");
            reach::complete(
                &self.program,
                &self.function_mapping,
                &self.core_functions,
                &self.type_implementations,
                &hot_ast,
            )
        };
        let whole = self.program.whole.get_or_init(|| {
            // The run may be deep in its own stack.
            let compiled = std::thread::scope(|scope| {
                std::thread::Builder::new()
                    .stack_size(VM_THREAD_STACK_SIZE)
                    .spawn_scoped(scope, compile)
                    .map_err(|error| error.to_string())?
                    .join()
                    .map_err(|_| "the compiler panicked".to_string())?
            });
            compiled
                .map(Arc::new)
                .inspect_err(|error| {
                    tracing::error!("hot-std's other functions did not compile: {error}");
                })
                .ok()
        });
        let Some(whole) = whole else {
            return;
        };
        let started_with = std::mem::replace(&mut self.program, Arc::clone(&whole.program));
        // Compiled code holds pointers into it.
        self.started_with = Some(started_with);
        self.function_mapping = Arc::clone(&whole.function_mapping);
        self.core_functions = Arc::clone(&whole.core_functions);
        self.type_implementations = Arc::clone(&whole.type_implementations);
        self.core_variables = Arc::clone(&whole.core_variables);
        self.hot_ast = Some(Arc::clone(&whole.hot_ast));
        // What was worked out from all the names there are.
        self.sorted_key_indices = None;
        self.native_core_shadows = std::cell::OnceCell::new();
        self.core_name_memo.get_mut().clear();
        self.variadic_memo.get_mut().clear();
        self.native_wrappers.forget_names();
        self.jit.cover_functions(self.program.functions.len());
    }
}
