// Core language functions for  bytecode engine

use crate::lang::hot::r#type::HotResult;
use crate::val::Val;
use crate::validate_args;

/// VM-aware `do`: evaluate a lazy argument as if its expression were written
/// here. An Err value comes back as a value, and a halt inside it propagates.
/// Any other value, a function included, is returned as it is.
pub fn do_eval(vm: &mut crate::lang::runtime::vm::VirtualMachine, args: &[Val]) -> HotResult<Val> {
    validate_args!("::hot::core/do", args, 1);
    match vm.force_lazy(&args[0]) {
        Ok(result) => HotResult::Ok(result),
        Err(err) => {
            vm.record_halt(&err);
            HotResult::Err(Val::from(
                crate::lang::runtime::vm::VirtualMachine::halt_message(&err),
            ))
        }
    }
}

/// Check if a value is null
pub fn is_null(args: &[Val]) -> HotResult<Val> {
    validate_args!("is-null", args, 1);

    let result = matches!(args[0], Val::Null);
    HotResult::Ok(Val::Bool(result))
}
