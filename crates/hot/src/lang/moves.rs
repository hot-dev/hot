//! Which values an instruction may move instead of copy.
//!
//! A Vec or Map is shared storage, and a write copies it while anything else
//! still holds it. A value on its way to a writer is held by the variable it
//! was read from, the register it was loaded into, the registers it was moved
//! through and the argument list of the call, so the writer always found it
//! shared and building a collection one element at a time was quadratic.
//!
//! A [`plan`] marks, for each instruction of one function or lambda body,
//! the values that instruction is the last to read: registers whose value
//! nothing reads again, and variables whose binding nothing reads again. The
//! interpreter hands such a value on instead of copying it. An unmarked
//! operand is copied as before, so a plan only ever removes copies; an empty
//! plan (or one whose length doesn't match its instructions) removes none.
//!
//! What the plan relies on:
//!
//! - The compiler emits no jumps. Control leaves the straight line only at
//!   the flow instructions (`BeginFlow`, `EndFlow`, `CondBranchStart`,
//!   `CondBranchEnd`), which skip forward to another flow instruction, and
//!   by leaving the body. So the instructions between two flow instructions
//!   run in order, all or none (an error or a return ends the body), and
//!   nothing runs twice. A body that holds a jump gets an empty plan.
//! - A register is read only by instructions of the body that wrote it, as
//!   [`operands`] lists them. It is dead after a read when no later
//!   instruction reads it, or when the next instruction to touch it writes
//!   it and is certain to run before any later read: one in the same run,
//!   or one directly in a block that encloses the read (the body itself, a
//!   branch, a scope), where the instructions run in order once a flow
//!   nested in them has ended. A write between the branches of a flow is
//!   not certain: the flow skips to its end once a branch has run.
//! - A variable is read by name, and not only by the body's own
//!   instructions: the lambdas, thunks and local functions created in the
//!   body read its frame for as long as it is live, and a call through a
//!   bare name calls a local of that name before any function. So every
//!   string the body's instructions name counts as a read of the variable
//!   of that name, and a name anything nested in the body can read is never
//!   taken. Nor is a name the frame doesn't bind itself on every run of the
//!   body (a capture, or a local bound in one branch): another run of the
//!   same body can sit above this one and read such a name from this frame.
//! - `v[] x` and `m.k x` load a variable, write to it and store it again.
//!   Between the load and the store nothing runs that could look the name
//!   up, and an error there ends the body, so the binding's value can be
//!   taken for the write (see `held_until_stored`).
//! - `f(a.items) .. a.count` reads one part of a record and later only
//!   others. A variable whose last read could take it whole can as well be
//!   left with a hole where the part was, when each read that can follow is
//!   of another constant part, which the hole can't change (see `part_read`),
//!   or is there to write that part (see `part_written`, `part_replaced`).
//!   The access takes the part only from an object the variable alone holds,
//!   so nothing outside the frame sees the hole either.

use crate::lang::bytecode::{
    Constant, ConstantId, FlowType, FunctionId, FunctionInfo, Instruction, LambdaInfo, RegisterId,
};
use crate::val::Val;
use ahash::{AHashMap, AHashSet};

/// The bits of one instruction's entry in a plan.
pub mod flag {
    /// The instruction's first single-register operand, in the order
    /// [`super::operands`] lists them, is dead after it.
    pub const FIRST: u8 = 1;
    /// Its second single-register operand is dead after it.
    pub const SECOND: u8 = 1 << 1;
    /// Its third single-register operand is dead after it.
    pub const THIRD: u8 = 1 << 2;
    /// Every register of its operand range (a call's arguments, a Vec
    /// literal's elements) is dead after it.
    pub const RANGE: u8 = 1 << 3;
    /// On a `LoadVar`: this is the last read of a binding of the frame the
    /// body runs in, so the load may take the value out of the binding.
    pub const VAR: u8 = 1 << 4;
    /// On a property access: the next instruction to touch the object writes
    /// the part back (`m.items[] x` reads `m.items`, appends and stores it),
    /// so the access may take the part out of an object it alone holds.
    pub const PART: u8 = 1 << 5;
    /// On a `LoadVar` or `LoadVarOrDefault`: the binding it reads, one of
    /// the frame the body runs in, is stored again before anything can read
    /// it, so the load may take the value out of it. Unlike `VAR`, the name
    /// is read later.
    pub const REBOUND: u8 = 1 << 6;
    /// On a `LoadVar` and the `DotAccess` right after it, the register's
    /// only reader: nothing reads this part of the binding's value again
    /// (`a.items`, then `a.count`), so the access may take it out of the
    /// binding, which keeps the rest. On the loads that can follow, with no
    /// mark on the instruction after them for it: what they load may lack a
    /// part so taken. Any other read of the variable then is an error.
    pub const FIELD: u8 = 1 << 7;
}

/// The registers one instruction touches.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Operands {
    /// Registers read one at a time; position `n` goes with flag bit `n`.
    pub reads: [Option<RegisterId>; 3],
    /// A run of consecutive registers read: first register and count.
    pub range: Option<(RegisterId, u32)>,
    /// The register written.
    pub write: Option<RegisterId>,
    /// A register read and then written through (the target of an in-place
    /// write). It is never moved from: its value stays where it is.
    pub update: Option<RegisterId>,
    /// Bit `n` set: the read at position `n` is never marked dead. It holds
    /// what there is nothing to gain by moving (a callee's name, a
    /// condition, a number), and giving the register up after every such
    /// read would cost every call something.
    pub kept: u8,
}

impl Operands {
    fn reads(a: RegisterId) -> Self {
        Self {
            reads: [Some(a), None, None],
            ..Self::default()
        }
    }
    fn reads2(a: RegisterId, b: RegisterId) -> Self {
        Self {
            reads: [Some(a), Some(b), None],
            ..Self::default()
        }
    }
    fn range(start: RegisterId, count: u32) -> Self {
        Self {
            range: Some((start, count)),
            ..Self::default()
        }
    }
    fn writes(mut self, dest: RegisterId) -> Self {
        self.write = Some(dest);
        self
    }
    fn updates(mut self, target: RegisterId) -> Self {
        self.update = Some(target);
        self
    }
    /// Also read `register`, without ever moving it (see `kept`).
    fn also_keeps(mut self, register: RegisterId) -> Self {
        if let Some(position) = self.reads.iter().position(Option::is_none) {
            self.reads[position] = Some(register);
            self.kept |= 1 << position;
        }
        self
    }
    /// Never move the reads at `positions` (see `kept`).
    fn keeps(mut self, positions: u8) -> Self {
        self.kept |= positions;
        self
    }

    /// Every register the instruction reads, the updated one included.
    pub(crate) fn all_reads(&self) -> impl Iterator<Item = RegisterId> + '_ {
        let range = self
            .range
            .into_iter()
            .flat_map(|(start, count)| (0..count).map(move |offset| start + offset));
        self.reads
            .iter()
            .flatten()
            .copied()
            .chain(range)
            .chain(self.update)
    }
}

/// The registers `instruction` reads and writes, or `None` for a jump, whose
/// control flow a plan does not model.
///
/// The match has no wildcard arm: a new instruction must say here what it
/// reads, or a register it reads could be taken for dead.
pub fn operands(instruction: &Instruction) -> Option<Operands> {
    use Instruction as I;
    let none = Operands::default();
    Some(match instruction {
        I::LoadConst { dest, .. }
        | I::LoadFunctionRef { dest, .. }
        | I::LoadTypeRef { dest, .. }
        | I::DefineFunction { dest, .. }
        | I::LoadVar { dest, .. }
        | I::LoadVarOrDefault { dest, .. }
        | I::LoadGlobal { dest, .. }
        | I::LoadScoped { dest, .. }
        | I::CaptureVar { dest, .. } => none.writes(*dest),

        I::Move { dest, src }
        | I::Pipe { dest, src }
        | I::ExtractInnerVal { dest, src }
        | I::ConstructTyped { dest, src, .. }
        | I::WrapOk { dest, src }
        | I::CheckConstraint { dest, src, .. } => Operands::reads(*src).writes(*dest),

        I::GetTypePath { dest, value }
        | I::EnsureResult { dest, value }
        | I::ConsumeResult { dest, value } => Operands::reads(*value).writes(*dest),
        I::IsType {
            dest,
            value,
            type_path,
        } => Operands::reads2(*value, *type_path)
            .keeps(flag::SECOND)
            .writes(*dest),

        I::DotAccess { dest, object, .. } | I::DotAccessOrDefault { dest, object, .. } => {
            Operands::reads(*object).writes(*dest)
        }
        I::DynamicDotAccess {
            dest,
            object,
            property,
        } => Operands::reads2(*object, *property).writes(*dest),

        I::Add { dest, left, right }
        | I::Sub { dest, left, right }
        | I::Mul { dest, left, right }
        | I::Eq { dest, left, right }
        | I::Gt { dest, left, right }
        | I::Lt { dest, left, right } => Operands::reads2(*left, *right)
            .keeps(flag::FIRST | flag::SECOND)
            .writes(*dest),
        I::StrEndsWith {
            dest,
            string,
            suffix,
        } => Operands::reads2(*string, *suffix)
            .keeps(flag::FIRST | flag::SECOND)
            .writes(*dest),
        I::StrStartsWith {
            dest,
            string,
            prefix,
        } => Operands::reads2(*string, *prefix)
            .keeps(flag::FIRST | flag::SECOND)
            .writes(*dest),

        // `function` is the register that holds the callee.
        I::Call {
            dest,
            function,
            args_start,
            args_count,
        }
        | I::CallWithSpread {
            dest,
            function,
            args_start,
            args_count,
            ..
        } => Operands::range(*args_start, u32::from(*args_count))
            .also_keeps(*function)
            .writes(*dest),
        I::CallLambda {
            dest,
            lambda,
            args_start,
            args_count,
        } => Operands::range(*args_start, u32::from(*args_count))
            .also_keeps(*lambda)
            .writes(*dest),
        I::CallNative {
            dest,
            args_start,
            args_count,
            ..
        }
        | I::CallUserFunction {
            dest,
            args_start,
            args_count,
            ..
        } => Operands::range(*args_start, u32::from(*args_count)).writes(*dest),
        I::TailCall {
            args_start,
            args_count,
            ..
        } => Operands::range(*args_start, u32::from(*args_count)),
        I::TemplateInterpolate {
            dest,
            parts_start,
            parts_count,
        } => Operands::range(*parts_start, u32::from(*parts_count)).writes(*dest),
        I::CallLibBuiltin {
            dest,
            function,
            args,
        } => Operands::reads2(*function, *args)
            .keeps(flag::FIRST)
            .writes(*dest),

        I::MakeVec {
            dest,
            elements_start,
            count,
        }
        | I::MakeVecWithSpread {
            dest,
            elements_start,
            count,
            ..
        } => Operands::range(*elements_start, u32::from(*count)).writes(*dest),
        I::MakeMap {
            dest,
            entries_start,
            count,
        } => Operands::range(*entries_start, 2 * u32::from(*count)).writes(*dest),

        // In-place writes: the target keeps its value.
        I::VecPush { vec, value } | I::VecAppend { vec, value } => {
            Operands::reads(*value).updates(*vec)
        }
        I::SetElement {
            collection,
            index,
            value,
        } => Operands::reads2(*index, *value).updates(*collection),
        I::DotSet { object, value, .. } => Operands::reads(*value).updates(*object),
        I::DynamicDotSet {
            object,
            property,
            value,
            ..
        } => Operands::reads2(*property, *value).updates(*object),
        I::MergeMaps { dest, source } => Operands::reads(*source).updates(*dest),
        // A cond or match whose default arm ran keeps the value already in
        // `dest`, so ending the flow reads it.
        I::EndFlow { dest } => none.updates(*dest),

        I::StoreVar { value, .. } | I::StoreGlobal { value, .. } | I::StoreScoped { value, .. } => {
            Operands::reads(*value)
        }
        I::DeferredVarExpr { thunk, .. } => Operands::reads(*thunk),
        I::CondBranchStart { condition, .. } => Operands::reads(*condition).keeps(flag::FIRST),
        I::CondBranchEnd { result, .. } => Operands::reads(*result),
        I::Return { value } => Operands::reads(*value),
        I::ReturnIfErr { src } => Operands::reads(*src),

        I::BeginFlow { .. }
        | I::SetNamespace { .. }
        | I::EnterScope { .. }
        | I::ExitScope
        | I::BeginErrorCapture
        | I::EndErrorCapture
        | I::RegisterLocalImplementation { .. }
        | I::RegisterLocalType { .. }
        | I::ProvenArgs { .. }
        | I::CheckParam { .. } => none,

        I::Jump { .. } | I::JumpIf { .. } | I::JumpIfNot { .. } | I::CondBranch { .. } => {
            return None;
        }
    })
}

/// Whether control can leave the straight line at `instruction`: a skipped
/// branch resumes after its `CondBranchEnd`, and a flow that has run a
/// branch resumes at its `EndFlow`.
fn is_flow_boundary(instruction: &Instruction) -> bool {
    matches!(
        instruction,
        Instruction::BeginFlow { .. }
            | Instruction::EndFlow { .. }
            | Instruction::CondBranchStart { .. }
            | Instruction::CondBranchEnd { .. }
    )
}

/// The string constant `id` names, if it is one.
fn constant_name(constants: &[Constant], id: ConstantId) -> Option<&str> {
    match constants.get(id as usize)? {
        Constant::StringRef(name) | Constant::FunctionRef(name) | Constant::TypeRef(name) => {
            Some(name)
        }
        Constant::VariantTypeRef(type_ref) => Some(type_ref.name.as_str()),
        Constant::Val(Val::Str(name)) => Some(name),
        Constant::Val(_) => None,
    }
}

/// What the lambdas, thunks and function values among a body's constants
/// can name, at any time while the body's frame is live.
#[derive(Default)]
struct Named<'a> {
    /// Every name a nested body binds, captures or refers to.
    names: AHashSet<&'a str>,
    /// A constant holds a value whose names can't be listed: syntax kept
    /// for evaluation at run time, which looks its variables up by name.
    opaque: bool,
    /// Compiled functions of the program, so an overloaded `LambdaInfo` scans
    /// every signature registered under `lambda.overloads`.
    functions: &'a [FunctionInfo],
}

impl<'a> Named<'a> {
    /// Add the names the code inside `value` can read. A string held as
    /// data names nothing: only an instruction's own operand is looked up.
    fn add_value(
        &mut self,
        value: &'a Val,
        constants: &'a [Constant],
        is_local_function: &impl Fn(FunctionId) -> bool,
        depth: usize,
    ) {
        // Constants nest a few levels at most; anything deeper is treated
        // as unlistable rather than walked.
        if depth > 64 {
            self.opaque = true;
            return;
        }
        match value {
            Val::Vec(items) => {
                for item in items.iter() {
                    self.add_value(item, constants, is_local_function, depth + 1);
                }
            }
            Val::Map(entries) => {
                for (key, item) in entries.iter() {
                    self.add_value(key, constants, is_local_function, depth + 1);
                    self.add_value(item, constants, is_local_function, depth + 1);
                }
            }
            Val::Box(boxed) => {
                let any = boxed.as_any();
                if let Some(lambda) = any.downcast_ref::<LambdaInfo>() {
                    self.add_body(lambda, constants, is_local_function, depth + 1);
                } else if let Some(function) =
                    any.downcast_ref::<crate::lang::runtime::function_ref::FunctionRef>()
                {
                    self.names.insert(function.name.as_str());
                } else if any.downcast_ref::<crate::lang::refs::TypeRef>().is_none() {
                    self.opaque = true;
                }
            }
            Val::Str(_)
            | Val::Int(_)
            | Val::Dec(_)
            | Val::Bool(_)
            | Val::Byte(_)
            | Val::Bytes(_)
            | Val::Null => {}
        }
    }

    /// Add every name a nested body can read: its parameters, captures and
    /// each string its instructions refer to, to any depth.
    fn add_body(
        &mut self,
        lambda: &'a LambdaInfo,
        constants: &'a [Constant],
        is_local_function: &impl Fn(FunctionId) -> bool,
        depth: usize,
    ) {
        self.names
            .extend(lambda.parameters.iter().map(String::as_str));
        self.names
            .extend(lambda.capture_vars.iter().map(String::as_str));
        for (name, value) in &lambda.closure_env {
            self.names.insert(name);
            self.add_value(value, constants, is_local_function, depth + 1);
        }
        self.add_instructions(&lambda.instructions, constants, is_local_function, depth);
        if self.opaque {
            return;
        }
        if let Some(overloads_name) = lambda.overloads.as_deref() {
            for func in self.functions {
                if func.name == overloads_name {
                    self.names
                        .extend(func.param_names.iter().map(String::as_str));
                    self.add_instructions(&func.instructions, constants, is_local_function, depth);
                    if self.opaque {
                        return;
                    }
                }
            }
        }
    }

    fn add_instructions(
        &mut self,
        instructions: &'a [Instruction],
        constants: &'a [Constant],
        is_local_function: &impl Fn(FunctionId) -> bool,
        depth: usize,
    ) {
        for instruction in instructions {
            match instruction {
                Instruction::DeferredVarExpr { .. }
                | Instruction::LoadScoped { .. }
                | Instruction::StoreScoped { .. }
                | Instruction::CaptureVar { .. }
                | Instruction::DefineFunction { .. } => {
                    self.opaque = true;
                    return;
                }
                Instruction::CallUserFunction { function_id, .. }
                | Instruction::TailCall { function_id, .. }
                    if is_local_function(*function_id) =>
                {
                    self.opaque = true;
                    return;
                }
                _ => {}
            }
            for id in constant_operands(instruction).into_iter().flatten() {
                self.add_constant(id, constants, is_local_function, depth + 1);
            }
        }
    }

    fn add_constant(
        &mut self,
        id: ConstantId,
        constants: &'a [Constant],
        is_local_function: &impl Fn(FunctionId) -> bool,
        depth: usize,
    ) {
        match constants.get(id as usize) {
            // An instruction's own string operand is a name it can look up
            // (the variable a `LoadVar` reads is one), unlike a string held
            // inside a collection.
            Some(Constant::Val(value)) if !matches!(value, Val::Str(_)) => {
                self.add_value(value, constants, is_local_function, depth)
            }
            Some(_) => {
                if let Some(name) = constant_name(constants, id) {
                    self.names.insert(name);
                }
            }
            // A constant the pool doesn't hold can't be listed.
            None => self.opaque = true,
        }
    }
}

/// The constant-pool operands of `instruction`.
///
/// Exhaustive for the same reason as [`operands`].
fn constant_operands(instruction: &Instruction) -> [Option<ConstantId>; 3] {
    use Instruction as I;
    match instruction {
        I::LoadConst { constant, .. } => [Some(*constant), None, None],
        I::LoadFunctionRef { function_name, .. } => [Some(*function_name), None, None],
        I::LoadTypeRef { type_ref, .. } => [Some(*type_ref), None, None],
        I::BeginFlow { origin_name, .. } => [*origin_name, None, None],
        I::CondBranchStart { branch_name, .. } | I::CondBranchEnd { branch_name, .. } => {
            [Some(*branch_name), None, None]
        }
        I::DotAccess { property, .. } | I::DotSet { property, .. } => [Some(*property), None, None],
        I::DotAccessOrDefault {
            property,
            default_value,
            ..
        } => [Some(*property), Some(*default_value), None],
        I::ConstructTyped { type_info, .. } => [Some(*type_info), None, None],
        I::LoadVar { var_name, .. }
        | I::StoreVar { var_name, .. }
        | I::LoadScoped { var_name, .. }
        | I::StoreScoped { var_name, .. }
        | I::DeferredVarExpr { var_name, .. }
        | I::CaptureVar { var_name, .. } => [Some(*var_name), None, None],
        I::LoadVarOrDefault {
            var_name,
            default_value,
            ..
        } => [Some(*var_name), Some(*default_value), None],
        I::SetNamespace { namespace } => [Some(*namespace), None, None],
        I::LoadGlobal {
            namespace,
            var_name,
            ..
        }
        | I::StoreGlobal {
            namespace,
            var_name,
            ..
        } => [Some(*namespace), Some(*var_name), None],
        I::RegisterLocalImplementation {
            source_type,
            target_type,
            implementation_function_name,
        } => [
            Some(*source_type),
            Some(*target_type),
            Some(*implementation_function_name),
        ],
        I::RegisterLocalType {
            type_name,
            constructor_function_name,
        } => [Some(*type_name), Some(*constructor_function_name), None],
        I::CheckConstraint { spec, .. } => [Some(*spec), None, None],
        I::CheckParam { var_name, spec, .. } => [Some(*var_name), Some(*spec), None],

        I::Move { .. }
        | I::EndFlow { .. }
        | I::CondBranch { .. }
        | I::Pipe { .. }
        | I::DefineFunction { .. }
        | I::Add { .. }
        | I::Sub { .. }
        | I::Mul { .. }
        | I::Eq { .. }
        | I::StrEndsWith { .. }
        | I::StrStartsWith { .. }
        | I::Gt { .. }
        | I::Lt { .. }
        | I::Call { .. }
        | I::CallNative { .. }
        | I::CallLambda { .. }
        | I::CallWithSpread { .. }
        | I::CallUserFunction { .. }
        | I::TailCall { .. }
        | I::TemplateInterpolate { .. }
        | I::DynamicDotAccess { .. }
        | I::DynamicDotSet { .. }
        | I::VecAppend { .. }
        | I::GetTypePath { .. }
        | I::CallLibBuiltin { .. }
        | I::Jump { .. }
        | I::JumpIf { .. }
        | I::JumpIfNot { .. }
        | I::Return { .. }
        | I::ExtractInnerVal { .. }
        | I::IsType { .. }
        | I::EnsureResult { .. }
        | I::ConsumeResult { .. }
        | I::MakeVec { .. }
        | I::MakeMap { .. }
        | I::VecPush { .. }
        | I::MakeVecWithSpread { .. }
        | I::SetElement { .. }
        | I::MergeMaps { .. }
        | I::EnterScope { .. }
        | I::ExitScope
        | I::ReturnIfErr { .. }
        | I::BeginErrorCapture
        | I::EndErrorCapture
        | I::WrapOk { .. }
        | I::ProvenArgs { .. } => [None, None, None],
    }
}

/// The plan for one body: one entry of [`flag`] bits per instruction.
///
/// `parameters` are the names the body's frame binds on entry, `constants`
/// the pool its instructions index, and `is_local_function` says whether a
/// function id is that of a lambda or of a function defined in another
/// function's body, whose frame reads the names it doesn't bind from its
/// caller's.
pub fn plan(
    instructions: &[Instruction],
    parameters: &[String],
    constants: &[Constant],
    is_local_function: &dyn Fn(FunctionId) -> bool,
) -> Vec<u8> {
    plan_with_functions(instructions, parameters, constants, &[], is_local_function)
}

/// [`plan`] with `functions` so overloaded local function closures inspect all
/// of their registered signatures.
pub fn plan_with_functions(
    instructions: &[Instruction],
    parameters: &[String],
    constants: &[Constant],
    functions: &[FunctionInfo],
    is_local_function: &dyn Fn(FunctionId) -> bool,
) -> Vec<u8> {
    let mut flags = vec![0u8; instructions.len()];
    let Some(operands) = instructions
        .iter()
        .map(operands)
        .collect::<Option<Vec<Operands>>>()
    else {
        return flags;
    };
    let regions = Regions::of(instructions);
    plan_registers(instructions, &operands, regions.as_ref(), &mut flags);
    plan_parts(instructions, constants, &operands, &mut flags);
    report_calls_keeping_arguments(instructions, &flags);
    if let Some(regions) = &regions {
        plan_variables(
            instructions,
            parameters,
            constants,
            functions,
            is_local_function,
            regions,
            &mut flags,
        );
    }
    flags
}

/// With `HOT_MOVES_REPORT` set, print a line for each call a plan leaves
/// copying its arguments (see [`calls_keeping_arguments`]), and a count of
/// the calls planned. Run over the test suites, this is the scan of all the
/// bytecode they compile.
fn report_calls_keeping_arguments(instructions: &[Instruction], plan: &[u8]) {
    static REPORT: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*REPORT.get_or_init(|| std::env::var_os("HOT_MOVES_REPORT").is_some()) {
        return;
    }
    let calls = instructions
        .iter()
        .filter(|instruction| {
            matches!(
                instruction,
                Instruction::Call { .. }
                    | Instruction::CallNative { .. }
                    | Instruction::CallLambda { .. }
                    | Instruction::CallWithSpread { .. }
                    | Instruction::CallUserFunction { .. }
                    | Instruction::TailCall { .. }
            )
        })
        .count();
    eprintln!("moves: planned {calls} calls");
    for index in calls_keeping_arguments(instructions, plan) {
        eprintln!("moves: call keeps its arguments: {:?}", instructions[index]);
    }
}

/// The calls of `instructions` whose arguments `plan` does not move: the
/// plan could not show that every register of the argument range is dead
/// after the call.
///
/// The compiler writes an argument register for one call. It reuses the
/// register afterwards (an inner call's argument slot becomes a slot of the
/// outer call), so a later instruction can read the register, but never the
/// value the call was given. A call listed here is one where the plan can't
/// see that, and it copies its arguments as before. In the bytecode of both
/// test suites there is none, and the compiler asserts as much of every body
/// it finishes in a debug build.
pub fn calls_keeping_arguments(instructions: &[Instruction], plan: &[u8]) -> Vec<usize> {
    use Instruction as I;
    instructions
        .iter()
        .enumerate()
        .filter(|(index, instruction)| {
            let (I::Call { args_count, .. }
            | I::CallNative { args_count, .. }
            | I::CallLambda { args_count, .. }
            | I::CallWithSpread { args_count, .. }
            | I::CallUserFunction { args_count, .. }
            | I::TailCall { args_count, .. }) = instruction
            else {
                return false;
            };
            *args_count > 0
                && plan
                    .get(*index)
                    .is_none_or(|entry| entry & flag::RANGE == 0)
        })
        .map(|(index, _)| index)
        .collect()
}

/// How the instructions of a body nest: the blocks control runs through in
/// order (the body, a branch, a scope) and the flows that hold branches.
struct Regions {
    /// The innermost region each instruction runs in.
    of: Vec<usize>,
    /// Each region's enclosing region; region 0 is the body.
    parent: Vec<usize>,
    /// Whether the instructions directly in a region run in order, each
    /// reached whenever the one before it finished. Not so between the
    /// branches of a flow, which skips to its end once a branch has run.
    in_order: Vec<bool>,
    /// What opened each region.
    kind: Vec<Region>,
}

/// What a region of a body is.
#[derive(Clone, Copy, PartialEq)]
enum Region {
    /// The body or a scope.
    Block,
    /// A flow that runs one of its branches and then skips to its end
    /// (`cond`, `match`, an inlined `if`).
    OneBranchFlow,
    /// Any other flow.
    Flow,
    /// A branch of a flow.
    Branch,
}

impl Regions {
    /// The regions of `instructions`, or `None` when its scopes, flows and
    /// branches don't nest properly.
    fn of(instructions: &[Instruction]) -> Option<Self> {
        use Instruction as I;
        let mut regions = Regions {
            of: Vec::with_capacity(instructions.len()),
            parent: vec![0],
            in_order: vec![true],
            kind: vec![Region::Block],
        };
        // The open regions, each with the instruction that opened it.
        let mut open: Vec<(usize, &Instruction)> = Vec::new();
        let mut current = 0;
        for instruction in instructions {
            match instruction {
                // An opener runs in the region it is found in.
                I::EnterScope { .. } | I::BeginFlow { .. } | I::CondBranchStart { .. } => {
                    regions.of.push(current);
                    regions.parent.push(current);
                    regions
                        .in_order
                        .push(!matches!(instruction, I::BeginFlow { .. }));
                    regions.kind.push(match instruction {
                        I::BeginFlow {
                            flow_type: FlowType::Cond | FlowType::Match,
                            ..
                        } => Region::OneBranchFlow,
                        I::BeginFlow { .. } => Region::Flow,
                        I::CondBranchStart { .. } => Region::Branch,
                        _ => Region::Block,
                    });
                    open.push((current, instruction));
                    current = regions.parent.len() - 1;
                }
                I::ExitScope | I::EndFlow { .. } | I::CondBranchEnd { .. } => {
                    let (outer, opener) = open.pop()?;
                    let pairs = matches!(
                        (opener, instruction),
                        (I::EnterScope { .. }, I::ExitScope)
                            | (I::BeginFlow { .. }, I::EndFlow { .. })
                            | (I::CondBranchStart { .. }, I::CondBranchEnd { .. })
                    );
                    if !pairs {
                        return None;
                    }
                    // A branch's end runs only when its branch did. The end
                    // of a scope or a flow runs in the region around it.
                    regions
                        .of
                        .push(if matches!(instruction, I::CondBranchEnd { .. }) {
                            current
                        } else {
                            outer
                        });
                    current = outer;
                }
                _ => regions.of.push(current),
            }
        }
        open.is_empty().then_some(regions)
    }

    /// Whether region `outer` is `inner` or encloses it.
    fn encloses(&self, outer: usize, mut inner: usize) -> bool {
        loop {
            if inner == outer {
                return true;
            }
            if inner == 0 {
                return false;
            }
            inner = self.parent[inner];
        }
    }

    /// Whether no branch of the flow `flow` starts or ends from the
    /// instruction at `from` to the one at `to`, both in the flow. What tests one
    /// branch then runs in order, as in a block, whatever flows it holds of
    /// its own: `if(f(a, if(b, 0, 1)), ..)`.
    fn no_branch_between(
        &self,
        instructions: &[Instruction],
        flow: usize,
        from: usize,
        to: usize,
    ) -> bool {
        (from..to).all(|at| match instructions[at] {
            Instruction::CondBranchStart { .. } => self.of[at] != flow,
            Instruction::CondBranchEnd { .. } => self.parent[self.of[at]] != flow,
            _ => true,
        })
    }

    /// Whether the instruction at `later` can still run once the one at
    /// `earlier`, which comes before it in the body, has. It can't when
    /// `earlier` is in a branch of a flow that runs one branch and `later`
    /// is elsewhere in that flow: in another branch, or in the test of
    /// one. Having run a branch, such a flow skips to its end.
    fn may_follow(&self, earlier: usize, later: usize) -> bool {
        let target = self.of[later];
        let mut inner = self.of[earlier];
        if self.encloses(inner, target) {
            return true;
        }
        // Climb to the innermost region that holds both. `inner` is then
        // the region under it that holds `earlier` alone.
        while inner != 0 {
            let outer = self.parent[inner];
            if self.encloses(outer, target) {
                return !(self.kind[outer] == Region::OneBranchFlow
                    && self.kind[inner] == Region::Branch);
            }
            inner = outer;
        }
        true
    }
}

/// Mark the register operands that are dead after their instruction.
fn plan_registers(
    instructions: &[Instruction],
    operands: &[Operands],
    regions: Option<&Regions>,
    flags: &mut [u8],
) {
    /// One instruction's use of a register. An instruction that reads and
    /// writes the same register reads it first.
    #[derive(Clone, Copy, PartialEq)]
    enum Touch {
        Reads,
        Writes,
    }
    // Every touch of each register, in instruction order.
    let mut touches: AHashMap<RegisterId, Vec<(usize, Touch)>> = AHashMap::new();
    // The run each instruction belongs to: the instructions between two
    // flow instructions, which is a run of its own.
    let mut run_of = Vec::with_capacity(instructions.len());
    let mut run = 0usize;
    for (index, ops) in operands.iter().enumerate() {
        let boundary = is_flow_boundary(&instructions[index]);
        if boundary {
            run += 1;
        }
        run_of.push(run);
        if boundary {
            run += 1;
        }
        let mut read = false;
        for register in ops.all_reads() {
            let seen = touches.entry(register).or_default();
            if seen.last() != Some(&(index, Touch::Reads)) {
                seen.push((index, Touch::Reads));
            }
            read |= ops.write == Some(register);
        }
        if let Some(register) = ops.write
            && !read
        {
            touches
                .entry(register)
                .or_default()
                .push((index, Touch::Writes));
        }
    }

    for (index, ops) in operands.iter().enumerate() {
        let dead = |register: RegisterId| {
            // A register the instruction writes holds its result afterwards,
            // and one it reads twice must outlive the first read.
            if ops.write == Some(register)
                || ops.update == Some(register)
                || ops.all_reads().filter(|read| *read == register).count() != 1
            {
                return false;
            }
            let Some(seen) = touches.get(&register) else {
                return false;
            };
            let later = seen.partition_point(|(at, _)| *at <= index);
            match seen.get(later) {
                // Nothing touches it again.
                None => true,
                Some((_, Touch::Reads)) => false,
                // The next touch replaces the value. That ends this one
                // only if the write is certain to run before a later read.
                Some((write, Touch::Writes)) => {
                    run_of[*write] == run_of[index]
                        || regions.is_some_and(|regions| {
                            let block = regions.of[*write];
                            regions.encloses(block, regions.of[index])
                                && (regions.in_order[block]
                                    || regions.no_branch_between(
                                        instructions,
                                        block,
                                        index,
                                        *write,
                                    ))
                        })
                }
            }
        };
        let mut entry = 0u8;
        for (position, register) in ops.reads.iter().enumerate() {
            if ops.kept & (1 << position) == 0 && register.is_some_and(dead) {
                entry |= 1 << position;
            }
        }
        if let Some((start, count)) = ops.range
            && count > 0
            && (0..count).all(|offset| dead(start + offset))
        {
            entry |= flag::RANGE;
        }
        flags[index] = entry;
    }
}

/// Mark the `LoadVar`s that are the last read of a binding of the body's
/// own frame.
fn plan_variables<'a>(
    instructions: &'a [Instruction],
    parameters: &[String],
    constants: &'a [Constant],
    functions: &'a [FunctionInfo],
    is_local_function: &dyn Fn(FunctionId) -> bool,
    regions: &Regions,
    flags: &mut [u8],
) {
    use Instruction as I;

    /// Where the body first binds a name, and whether every read of the
    /// name since has been inside the region of that binding.
    struct Binding {
        region: usize,
        covers_reads: bool,
    }
    let mut bindings: AHashMap<&str, Binding> = AHashMap::new();
    // Where each name is bound, in order.
    let mut stores: AHashMap<&str, Vec<usize>> = AHashMap::new();
    // Names read before the body binds them: they are its captures, or its
    // caller's or namespace's variables.
    let mut read_unbound: AHashSet<&str> = AHashSet::new();
    // The instructions that name each string outside a binding, in order.
    let mut named_at: AHashMap<&str, Vec<usize>> = AHashMap::new();
    // Every string a nested body or a collection constant holds.
    let mut nested = Named {
        functions,
        ..Named::default()
    };
    for (index, instruction) in instructions.iter().enumerate() {
        match instruction {
            // A parallel flow binds and reads its names when it ends, in
            // other VMs; lookups by scope depth and function definitions
            // read names this pass doesn't follow.
            I::DeferredVarExpr { .. }
            | I::LoadScoped { .. }
            | I::StoreScoped { .. }
            | I::CaptureVar { .. }
            | I::DefineFunction { .. } => return,
            // A function defined in another's body reads the names it
            // doesn't bind from the frame of whoever called it.
            I::CallUserFunction { function_id, .. } | I::TailCall { function_id, .. }
                if is_local_function(*function_id) =>
            {
                return;
            }
            _ => {}
        }

        let binds = match instruction {
            I::StoreVar { var_name, .. } => Some(*var_name),
            _ => None,
        };
        if let Some(id) = binds {
            let Some(name) = constant_name(constants, id) else {
                return;
            };
            stores.entry(name).or_default().push(index);
            if !read_unbound.contains(name) {
                // A name bound in a scope or a branch is gone, or was never
                // bound, outside it.
                bindings.entry(name).or_insert_with(|| Binding {
                    region: regions.of[index],
                    covers_reads: true,
                });
            }
            continue;
        }

        for id in constant_operands(instruction).into_iter().flatten() {
            match constants.get(id as usize) {
                // A collection or a nested body: whatever it names is read
                // at a time this pass can't place.
                Some(Constant::Val(value)) if !matches!(value, Val::Str(_)) => {
                    nested.add_value(value, constants, &is_local_function, 0);
                }
                Some(_) => {
                    let Some(name) = constant_name(constants, id) else {
                        continue;
                    };
                    named_at.entry(name).or_default().push(index);
                    match bindings.get_mut(name) {
                        Some(binding) => {
                            binding.covers_reads &=
                                regions.encloses(binding.region, regions.of[index]);
                        }
                        None => {
                            read_unbound.insert(name);
                        }
                    }
                }
                None => return,
            }
        }
        if nested.opaque {
            return;
        }
    }
    // Whether every read of `name` finds a binding of the body's own frame.
    let is_own = |name: &str| {
        parameters.iter().any(|parameter| parameter == name)
            || bindings
                .get(name)
                .is_some_and(|binding| binding.covers_reads)
    };
    for (index, instruction) in instructions.iter().enumerate() {
        let I::LoadVar { var_name, .. } = instruction else {
            continue;
        };
        let Some(name) = constant_name(constants, *var_name) else {
            continue;
        };
        if !is_own(name) || nested.names.contains(name) {
            continue;
        }
        let Some(named) = named_at.get(name) else {
            continue;
        };
        let stores = stores.get(name).map(Vec::as_slice).unwrap_or_default();
        let Some(later) = later_reads(regions, named, stores, index) else {
            continue;
        };
        if later.is_empty() {
            flags[index] |= flag::VAR;
        } else if let Some(part) = part_read(instructions, constants, flags, index)
            && later.iter().all(|&at| {
                part_read(instructions, constants, flags, at)
                    .is_some_and(|other| other.is_apart_from(part))
                    || part_written(instructions, constants, at) == Some(part)
                    || part_replaced(instructions, constants, flags, at, part)
            })
        {
            flags[index] |= flag::FIELD;
            flags[index + 1] |= flag::FIELD;
            for at in later {
                flags[at] |= flag::FIELD;
            }
        }
    }
    let mut stored: AHashSet<(usize, &str)> = parameters
        .iter()
        .map(|parameter| (0, parameter.as_str()))
        .collect();
    for (index, instruction) in instructions.iter().enumerate() {
        match instruction {
            I::StoreVar { var_name, .. } => {
                if let Some(name) = constant_name(constants, *var_name) {
                    stored.insert((regions.of[index], name));
                }
            }
            I::LoadVar { var_name, .. } | I::LoadVarOrDefault { var_name, .. } => {
                if let Some(name) = constant_name(constants, *var_name)
                    && !nested.names.contains(name)
                    // The binding it reads is the one the store replaces, or
                    // one of an outer block that nothing reads again: the
                    // reads after the store in this block see the new one.
                    && (stored.contains(&(regions.of[index], name))
                        || is_own(name)
                            && named_at.get(name).is_some_and(|named| {
                                nothing_follows_outside(regions, named, index)
                            }))
                    && held_until_stored(instructions, constants, name, index)
                {
                    flags[index] |= flag::REBOUND;
                }
            }
            _ => {}
        }
    }
}

/// Whether the value of `name` that the instruction at `index` loads is
/// stored under that name again before anything can look the name up: only
/// the instructions of a deep assignment stand between the two.
fn held_until_stored(
    instructions: &[Instruction],
    constants: &[Constant],
    name: &str,
    index: usize,
) -> bool {
    use Instruction as I;
    for instruction in &instructions[index + 1..] {
        match instruction {
            I::StoreVar { var_name, .. } => {
                return constant_name(constants, *var_name) == Some(name);
            }
            I::LoadVar { var_name, .. } | I::LoadVarOrDefault { var_name, .. } => {
                if constant_name(constants, *var_name) == Some(name) {
                    return false;
                }
            }
            I::LoadConst { .. }
            | I::Move { .. }
            | I::DotAccess { .. }
            | I::DotAccessOrDefault { .. }
            | I::DynamicDotAccess { .. }
            | I::DotSet { .. }
            | I::DynamicDotSet { .. }
            | I::VecAppend { .. } => {}
            _ => return false,
        }
    }
    false
}

/// Mark the property accesses whose object is next touched by the write that
/// puts the part back (`Instruction::DotSet`'s `back`).
fn plan_parts(
    instructions: &[Instruction],
    constants: &[Constant],
    operands: &[Operands],
    flags: &mut [u8],
) {
    use Instruction as I;
    /// The property an access or a write names.
    #[derive(PartialEq)]
    enum Property<'a> {
        Named(ConstantId),
        /// The variable its register was last loaded from.
        Variable(&'a str),
    }
    let loaded_from = |register: RegisterId, before: usize| {
        let load = instructions[..before]
            .iter()
            .zip(operands)
            .rev()
            .take(2)
            .find(|(_, ops)| ops.write == Some(register))?;
        match load.0 {
            I::LoadVar { var_name, .. } => constant_name(constants, *var_name),
            _ => None,
        }
    };
    for (index, instruction) in instructions.iter().enumerate() {
        let (object, property) = match instruction {
            I::DotAccess {
                object, property, ..
            }
            | I::DotAccessOrDefault {
                object, property, ..
            } => (*object, Some(Property::Named(*property))),
            I::DynamicDotAccess {
                object, property, ..
            } => (
                *object,
                loaded_from(*property, index).map(Property::Variable),
            ),
            _ => continue,
        };
        let Some(property) = property else { continue };
        for (offset, next) in instructions[index + 1..].iter().enumerate() {
            let at = index + 1 + offset;
            let ops = &operands[at];
            let same = match next {
                I::DotSet {
                    object: target,
                    property: written,
                    back: true,
                    ..
                } => *target == object && property == Property::Named(*written),
                I::DynamicDotSet {
                    object: target,
                    property: written,
                    back: true,
                    ..
                } => {
                    *target == object
                        && loaded_from(*written, at).map(Property::Variable).as_ref()
                            == Some(&property)
                }
                _ => false,
            };
            if same {
                flags[index] |= flag::PART;
                break;
            }
            // A deep assignment is a straight line: nothing else reads the
            // object, and nothing rebinds the variable it is indexed by.
            let in_line = matches!(
                next,
                I::LoadConst { .. }
                    | I::LoadVar { .. }
                    | I::DotAccess { .. }
                    | I::DotAccessOrDefault { .. }
                    | I::DynamicDotAccess { .. }
                    | I::DotSet { .. }
                    | I::DynamicDotSet { .. }
                    | I::VecAppend { .. }
            );
            if !in_line
                || ops.write == Some(object)
                || ops.all_reads().any(|register| register == object)
            {
                break;
            }
        }
    }
}

/// How many later mentions of a name [`later_reads`] will rule out one by
/// one. A read with more after it than this is not a last read.
const LATER_MENTIONS: usize = 32;

/// A part of a value that a constant property names. Two that are equal are
/// the same item of any value.
#[derive(Clone, Copy, PartialEq)]
enum Part<'a> {
    Name(&'a str),
    /// A position in a Vec, or a Map's Int key.
    At(i64),
}

impl<'a> Part<'a> {
    /// The part `property` names. `None` for a name of a value's own
    /// representation (`$type`, `$val`), which says how its other parts are
    /// read.
    fn of(constants: &'a [Constant], property: ConstantId) -> Option<Self> {
        let name: &str = match constants.get(property as usize)? {
            Constant::Val(Val::Int(position)) => return Some(Part::At(*position)),
            Constant::Val(Val::Str(name)) => name,
            Constant::StringRef(name) => name,
            _ => return None,
        };
        if name.starts_with('$') {
            return None;
        }
        Some(Part::Name(name))
    }

    /// The position in a Vec that this finds. A name can read as one (`"0"`).
    fn position(self) -> Option<i64> {
        match self {
            Part::Name(name) => name.parse().ok(),
            Part::At(position) => Some(position),
        }
    }

    /// Whether this and `other` are never the same item. `"0"` and `0` are
    /// neither equal nor apart: one item of a Vec, and two of a Map.
    fn is_apart_from(self, other: Self) -> bool {
        self != other && (self.position().is_none() || self.position() != other.position())
    }
}

/// The part that the `LoadVar` at `index` is loaded for: the instruction
/// after it reads a constant property of the register, and nothing else reads
/// the register. `None` when it is loaded for anything more.
fn part_read<'a>(
    instructions: &[Instruction],
    constants: &'a [Constant],
    flags: &[u8],
    index: usize,
) -> Option<Part<'a>> {
    match (&instructions[index], instructions.get(index + 1)?) {
        (
            Instruction::LoadVar { dest, .. },
            Instruction::DotAccess {
                object, property, ..
            },
        ) if object == dest && flags[index + 1] & flag::FIRST != 0 => {
            Part::of(constants, *property)
        }
        _ => None,
    }
}

/// The part that the load of a variable at `index` is loaded to replace
/// (`a.items v`): the instruction after it writes it.
fn part_written<'a>(
    instructions: &[Instruction],
    constants: &'a [Constant],
    index: usize,
) -> Option<Part<'a>> {
    match (&instructions[index], instructions.get(index + 1)?) {
        (
            Instruction::LoadVar { dest, .. } | Instruction::LoadVarOrDefault { dest, .. },
            Instruction::DotSet {
                object, property, ..
            },
        ) if object == dest => Part::of(constants, *property),
        _ => None,
    }
}

/// Whether the variable loaded at `index` is spread into a map in which
/// `part` is then set before anything can read it: the spread's source is
/// gone by then, and the map has the new part (`{...a, items: x}`, as
/// `Compiler::compile_replacing_spread` lays it out).
fn part_replaced(
    instructions: &[Instruction],
    constants: &[Constant],
    flags: &[u8],
    index: usize,
    part: Part<'_>,
) -> bool {
    use Instruction as I;
    let Some(
        [
            I::LoadVar { dest: loaded, .. },
            I::MergeMaps { dest: map, source },
            entries @ ..,
        ],
    ) = instructions.get(index..)
    else {
        return false;
    };
    // A position is not always the key that a literal sets.
    if part.position().is_some()
        || source != loaded
        || map == source
        || flags[index + 1] & flag::FIRST == 0
    {
        return false;
    }
    let mut entries = entries.iter();
    while let (
        Some(I::LoadConst {
            dest: key,
            constant,
        }),
        Some(I::SetElement {
            collection,
            index: set,
            value,
        }),
    ) = (entries.next(), entries.next())
        && collection == map
        && set == key
        && key != map
        && value != map
    {
        if Part::of(constants, *constant) == Some(part) {
            return true;
        }
    }
    false
}

/// The instructions of `named` (those that name a variable, in order) that
/// can still read the value the one at `index` does: not those in branches
/// that don't run once it has, nor those after one of `stores` has bound the
/// variable again. `None` when there are too many to tell.
fn later_reads(
    regions: &Regions,
    named: &[usize],
    stores: &[usize],
    index: usize,
) -> Option<Vec<usize>> {
    let later = &named[named.partition_point(|at| *at <= index)..];
    // A read that follows a store in the store's block finds what it bound.
    let bound_again = |at: usize| {
        stores
            .iter()
            .filter(|store| (index..at).contains(*store))
            .any(|store| {
                let block = regions.of[*store];
                regions.in_order[block] && regions.encloses(block, regions.of[at])
            })
    };
    (later.len() <= LATER_MENTIONS && stores.len() <= LATER_MENTIONS).then(|| {
        later
            .iter()
            .copied()
            .filter(|at| regions.may_follow(index, *at) && !bound_again(*at))
            .collect()
    })
}

/// Whether none of the instructions `named` that are outside the block of the
/// one at `index` can run after it.
fn nothing_follows_outside(regions: &Regions, named: &[usize], index: usize) -> bool {
    let block = regions.of[index];
    let later = &named[named.partition_point(|at| *at <= index)..];
    regions.in_order[block]
        && later.len() <= LATER_MENTIONS
        && later
            .iter()
            .all(|at| regions.encloses(block, regions.of[*at]) || !regions.may_follow(index, *at))
}

/// The parameters of a body, as a bit per position (the first 64), whose
/// binding the body gives up at a `VAR` load. Nothing the body creates
/// reads such a name (see [`plan`]), so a frame the VM keeps for the call's
/// name lookups need not hold its value.
pub fn taken_parameters(
    instructions: &[Instruction],
    plan: &[u8],
    parameters: &[String],
    constants: &[Constant],
) -> u64 {
    if plan.len() != instructions.len() {
        return 0;
    }
    let mut taken = 0u64;
    for (instruction, entry) in instructions.iter().zip(plan) {
        if entry & flag::VAR == 0 {
            continue;
        }
        if let Instruction::LoadVar { var_name, .. } = instruction
            && let Some(name) = constant_name(constants, *var_name)
            && let Some(position) = parameters.iter().position(|parameter| parameter == name)
            && position < 64
        {
            taken |= 1 << position;
        }
    }
    taken
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lang::bytecode::ScopeType;

    /// The plan of a body whose names don't matter.
    fn registers_only(instructions: &[Instruction]) -> Vec<u8> {
        plan(instructions, &[], &[], &|_| false)
    }

    fn strings(names: &[&str]) -> Vec<Constant> {
        names
            .iter()
            .map(|name| Constant::StringRef((*name).into()))
            .collect()
    }

    fn plan_of(
        instructions: &[Instruction],
        parameters: &[&str],
        constants: &[Constant],
    ) -> Vec<u8> {
        let parameters: Vec<String> = parameters.iter().map(|name| name.to_string()).collect();
        plan(instructions, &parameters, constants, &|_| false)
    }

    fn load(dest: RegisterId, var_name: ConstantId) -> Instruction {
        Instruction::LoadVar { dest, var_name }
    }
    fn mov(dest: RegisterId, src: RegisterId) -> Instruction {
        Instruction::Move { dest, src }
    }
    fn call(dest: RegisterId, function: RegisterId, args_start: RegisterId, n: u8) -> Instruction {
        Instruction::Call {
            dest,
            function,
            args_start,
            args_count: n,
        }
    }
    fn constant(dest: RegisterId, constant: ConstantId) -> Instruction {
        Instruction::LoadConst { dest, constant }
    }

    #[test]
    fn a_register_rewritten_before_its_next_read_is_dead() {
        // assoc(assoc(m, ..), ..): the inner call's argument slot is reused
        // for an argument of the outer call.
        let body = [
            load(5, 0),       // m
            mov(4, 5),        // inner arg 0
            constant(9, 1),   // "assoc"
            call(3, 9, 4, 1), // inner call
            mov(2, 3),        // outer arg 0
            constant(4, 1),   // slot 4 again, as a temporary
            mov(3, 4),        // outer arg 1
            constant(9, 1),
            call(1, 9, 2, 2),
            Instruction::Return { value: 1 },
        ];
        let plan = registers_only(&body);
        assert_eq!(plan[1], flag::FIRST, "the temporary is moved to the slot");
        assert_eq!(plan[3] & flag::RANGE, flag::RANGE, "the inner call takes");
        assert_eq!(plan[4], flag::FIRST);
        assert_eq!(plan[8] & flag::RANGE, flag::RANGE);
        assert_eq!(plan[9], flag::FIRST);
    }

    #[test]
    fn a_deep_assignment_takes_the_value_it_stores_back() {
        // m.items[] x, then a read of m
        let constants = strings(&["m", "items", "x", "empty"]);
        let or_default = |dest, object, property| Instruction::DotAccessOrDefault {
            dest,
            object,
            property,
            default_value: 3,
        };
        let append = Instruction::VecAppend { vec: 3, value: 1 };
        let write_back = |property| Instruction::DotSet {
            object: 2,
            property,
            value: 3,
            back: true,
        };
        let store = |var_name| Instruction::StoreVar { var_name, value: 2 };
        let body = |middle: Vec<Instruction>| {
            let mut body = vec![load(1, 2), load(2, 0)];
            body.extend(middle);
            body.extend([load(4, 0), Instruction::Return { value: 4 }]);
            plan_of(&body, &["m", "x"], &constants)
        };
        let plan = body(vec![
            or_default(3, 2, 1),
            append.clone(),
            write_back(1),
            store(0),
        ]);
        assert_eq!(
            plan[1] & flag::REBOUND,
            flag::REBOUND,
            "m is stored before it is read"
        );
        assert_eq!(plan[2] & flag::PART, flag::PART, "m.items is written back");
        // Written back under another name, or read in between.
        let plan = body(vec![
            or_default(3, 2, 1),
            append.clone(),
            write_back(2),
            store(0),
        ]);
        assert_eq!(plan[2] & flag::PART, 0);
        let plan = body(vec![
            or_default(3, 2, 1),
            mov(5, 2),
            append.clone(),
            write_back(1),
            store(0),
        ]);
        assert_eq!(plan[2] & flag::PART, 0);
        // Stored under another name, or a call in between.
        let plan = body(vec![
            or_default(3, 2, 1),
            append.clone(),
            write_back(1),
            store(2),
        ]);
        assert_eq!(plan[1], 0);
        let plan = body(vec![
            or_default(3, 2, 1),
            call(6, 5, 7, 0),
            append,
            write_back(1),
            store(0),
        ]);
        assert_eq!(plan[1], flag::VAR, "the last read of what m held");
    }

    #[test]
    fn a_value_bound_outside_a_branch_stays_for_what_follows() {
        // In a branch, the store binds a name of the branch's own.
        let constants = strings(&["m", "x"]);
        let body = [
            load(1, 1),
            cond_flow(),
            branch(1),
            load(2, 0),
            Instruction::VecAppend { vec: 2, value: 1 },
            Instruction::StoreVar {
                var_name: 0,
                value: 2,
            },
            Instruction::CondBranchEnd {
                branch_name: 0,
                result: 2,
            },
            Instruction::EndFlow { dest: 3 },
            load(4, 0),
            Instruction::Return { value: 4 },
        ];
        let plan = plan_of(&body, &["m", "x"], &constants);
        assert_eq!(plan[3], 0);
    }

    #[test]
    fn a_write_in_a_branch_takes_a_value_nothing_else_reads() {
        // if(x, { m[] x  f(m) }, m): the store binds a name of the branch's
        // own, which `f(m)` reads. The other branch doesn't run then.
        let constants = strings(&["m", "x"]);
        let body = |after: Option<Instruction>| {
            let mut body = vec![
                load(1, 1),
                cond_flow(),
                branch(1),
                load(2, 0),
                Instruction::VecAppend { vec: 2, value: 1 },
                Instruction::StoreVar {
                    var_name: 0,
                    value: 2,
                },
                load(5, 0),
                branch_end(5),
                constant(6, 1),
                branch(6),
                load(7, 0),
                branch_end(7),
                Instruction::EndFlow { dest: 3 },
            ];
            body.extend(after);
            plan_of(&body, &["m", "x"], &constants)
        };
        assert_eq!(body(None)[3] & flag::REBOUND, flag::REBOUND);
        assert_eq!(body(Some(load(4, 0)))[3], 0, "read after the flow");
    }

    #[test]
    fn a_register_read_later_is_not_dead() {
        let body = [
            constant(1, 0),
            mov(2, 1),
            constant(9, 0),
            call(3, 9, 2, 1),
            // Register 1 is read again, so the move above must copy.
            mov(4, 1),
            Instruction::Return { value: 4 },
        ];
        let plan = registers_only(&body);
        assert_eq!(plan[1], 0);
        assert_eq!(plan[3] & flag::RANGE, flag::RANGE);
        assert_eq!(plan[4], flag::FIRST);
    }

    #[test]
    fn a_write_in_another_run_does_not_end_a_register() {
        // The write to register 1 sits in a branch that may be skipped, so
        // the read after the flow can still see the first value.
        let body = [
            constant(1, 0),
            mov(2, 1),
            Instruction::BeginFlow {
                flow_type: crate::lang::bytecode::FlowType::Cond,
                result_modifier: crate::lang::bytecode::FlowResultModifier::One,
                source: None,
                origin_name: None,
            },
            Instruction::CondBranchStart {
                branch_name: 0,
                condition: 2,
                skip_target: 0,
            },
            constant(1, 0),
            Instruction::CondBranchEnd {
                branch_name: 0,
                result: 1,
            },
            Instruction::EndFlow { dest: 3 },
            mov(4, 1),
        ];
        let plan = registers_only(&body);
        assert_eq!(plan[1], 0, "register 1 is read after the flow");
        assert_eq!(plan[5], 0, "and the branch's own read is not its last");
        assert_eq!(plan[7], flag::FIRST);
    }

    fn cond_flow() -> Instruction {
        Instruction::BeginFlow {
            flow_type: crate::lang::bytecode::FlowType::Cond,
            result_modifier: crate::lang::bytecode::FlowResultModifier::One,
            source: None,
            origin_name: None,
        }
    }
    fn branch(condition: RegisterId) -> Instruction {
        Instruction::CondBranchStart {
            branch_name: 0,
            condition,
            skip_target: 0,
        }
    }
    fn branch_end(result: RegisterId) -> Instruction {
        Instruction::CondBranchEnd {
            branch_name: 0,
            result,
        }
    }

    #[test]
    fn a_read_in_each_branch_of_a_conditional_is_a_last_read() {
        // if(c, [...xs, 0], xs). Constant 0 names the branches.
        let constants = strings(&["branch", "xs"]);
        let body = [
            cond_flow(),
            constant(1, 0),
            branch(1),
            load(2, 1),
            branch_end(2),
            constant(3, 0),
            branch(3),
            load(4, 1),
            branch_end(4),
            Instruction::EndFlow { dest: 5 },
        ];
        let plan = plan_of(&body, &["xs"], &constants);
        assert_eq!(plan[3] & flag::VAR, flag::VAR, "the first branch's read");
        assert_eq!(plan[7] & flag::VAR, flag::VAR, "the second branch's read");

        // A read after the flow follows whichever branch ran.
        let mut read_after = body.to_vec();
        read_after.push(load(6, 1));
        let plan = plan_of(&read_after, &["xs"], &constants);
        assert_eq!(plan[3] & flag::VAR, 0);
        assert_eq!(plan[7] & flag::VAR, 0);
        assert_eq!(plan[10] & flag::VAR, flag::VAR);

        // A flow that runs every branch whose test holds runs both reads.
        let mut every_branch = body.to_vec();
        every_branch[0] = Instruction::BeginFlow {
            flow_type: FlowType::CondAll,
            result_modifier: crate::lang::bytecode::FlowResultModifier::One,
            source: None,
            origin_name: None,
        };
        let plan = plan_of(&every_branch, &["xs"], &constants);
        assert_eq!(plan[3] & flag::VAR, 0);
        assert_eq!(plan[7] & flag::VAR, flag::VAR);
    }

    #[test]
    fn a_read_in_a_test_is_followed_by_the_branches() {
        // cond { f(xs) => { xs } g(xs) => { 0 } }
        let constants = strings(&["branch", "xs"]);
        let body = [
            cond_flow(),
            load(1, 1),
            branch(1),
            load(2, 1),
            branch_end(2),
            load(3, 1),
            branch(3),
            constant(4, 0),
            branch_end(4),
            Instruction::EndFlow { dest: 5 },
        ];
        let plan = plan_of(&body, &["xs"], &constants);
        assert_eq!(plan[1] & flag::VAR, 0, "the first test's read");
        // Once the first branch has run, the flow skips the second test.
        assert_eq!(plan[3] & flag::VAR, flag::VAR, "the first branch's read");
        assert_eq!(plan[5] & flag::VAR, flag::VAR, "the second test's read");

        // A conditional inside the test of a branch: the branch follows
        // whichever of its branches ran.
        let body = [
            cond_flow(),
            cond_flow(),
            constant(1, 0),
            branch(1),
            load(2, 1),
            branch_end(2),
            Instruction::EndFlow { dest: 3 },
            branch(3),
            load(4, 1),
            branch_end(4),
            Instruction::EndFlow { dest: 5 },
        ];
        let plan = plan_of(&body, &["xs"], &constants);
        assert_eq!(plan[4] & flag::VAR, 0);
        assert_eq!(plan[8] & flag::VAR, flag::VAR);
    }

    #[test]
    fn a_read_in_a_branch_inside_a_branch_is_a_last_read() {
        // if(a, if(b, xs, xs), xs)
        let constants = strings(&["branch", "xs"]);
        let body = [
            cond_flow(),
            constant(1, 0),
            branch(1),
            cond_flow(),
            constant(2, 0),
            branch(2),
            load(3, 1),
            branch_end(3),
            constant(4, 0),
            branch(4),
            load(5, 1),
            branch_end(5),
            Instruction::EndFlow { dest: 6 },
            branch_end(6),
            constant(7, 0),
            branch(7),
            load(8, 1),
            branch_end(8),
            Instruction::EndFlow { dest: 9 },
        ];
        let plan = plan_of(&body, &["xs"], &constants);
        for read in [6, 10, 16] {
            assert_eq!(plan[read] & flag::VAR, flag::VAR, "the read at {read}");
        }
    }

    #[test]
    fn a_write_after_a_nested_flow_ends_a_register() {
        // f(g(x), if(c, a, b)): the slot g's argument was in is written
        // again for f, after the flow of the `if`. That write runs whatever
        // the flow did, so g's read of the slot was its value's last.
        let body = [
            constant(1, 0),
            call(2, 9, 1, 1),
            cond_flow(),
            branch(2),
            constant(5, 0),
            branch_end(5),
            Instruction::EndFlow { dest: 3 },
            constant(1, 0),
            call(4, 9, 1, 1),
        ];
        let plan = registers_only(&body);
        assert_eq!(plan[1] & flag::RANGE, flag::RANGE);
        assert!(calls_keeping_arguments(&body, &plan).is_empty());
    }

    #[test]
    fn a_write_between_branches_does_not_end_a_register() {
        // The write to register 1 is the second branch's condition. Once
        // the first branch has run the flow skips it, and the read after
        // the flow sees what the first branch read.
        let body = [
            constant(1, 0),
            cond_flow(),
            constant(8, 0),
            branch(8),
            call(2, 9, 1, 1),
            branch_end(2),
            constant(1, 0),
            branch(1),
            constant(6, 0),
            branch_end(6),
            Instruction::EndFlow { dest: 3 },
            mov(4, 1),
        ];
        let plan = registers_only(&body);
        assert_eq!(plan[4] & flag::RANGE, 0);
        assert_eq!(calls_keeping_arguments(&body, &plan), vec![4]);
        assert_eq!(plan[11], flag::FIRST);
    }

    #[test]
    fn a_test_runs_in_order_around_a_flow_it_holds() {
        // if(f(g(1), if(8, 1, _)), ..): the inner call's argument register 1
        // is the outer call's next slot, written after the inner `if`.
        let body = [
            cond_flow(),
            constant(1, 0),
            call(5, 9, 1, 1),
            cond_flow(),
            branch(8),
            constant(6, 0),
            branch_end(6),
            Instruction::EndFlow { dest: 7 },
            mov(1, 7),
            call(2, 9, 1, 1),
            branch(2),
            constant(3, 0),
            branch_end(3),
            Instruction::EndFlow { dest: 4 },
        ];
        let plan = registers_only(&body);
        assert_eq!(plan[2], flag::RANGE);
        assert!(calls_keeping_arguments(&body, &plan).is_empty());
        // What a branch ends with isn't replaced by the next one's test,
        // which the flow then skips.
        let body = [
            cond_flow(),
            branch(8),
            constant(1, 0),
            branch_end(1),
            constant(1, 0),
            branch(1),
            constant(3, 0),
            branch_end(3),
            Instruction::EndFlow { dest: 4 },
            mov(5, 1),
        ];
        assert_eq!(registers_only(&body)[3], 0);
    }

    #[test]
    fn flows_that_do_not_nest_leave_only_the_runs() {
        // An end without its start: a write is trusted only in its own run.
        let body = [
            constant(1, 0),
            mov(2, 1),
            Instruction::EndFlow { dest: 3 },
            constant(1, 0),
            mov(4, 1),
        ];
        let plan = registers_only(&body);
        assert_eq!(plan[1], 0);
        assert_eq!(plan[4], flag::FIRST);
    }

    #[test]
    fn a_callees_name_and_a_condition_stay_in_their_registers() {
        let body = [
            constant(1, 0),
            constant(9, 0),
            call(2, 9, 1, 1),
            branch(2),
            Instruction::CallLibBuiltin {
                dest: 3,
                function: 9,
                args: 2,
            },
        ];
        let plan = registers_only(&body);
        assert_eq!(plan[2], flag::RANGE, "the arguments move, the name stays");
        assert_eq!(plan[3], 0);
        assert_eq!(plan[4], flag::SECOND, "the argument Vec moves");
    }

    #[test]
    fn an_operand_the_instruction_writes_or_reads_twice_is_kept() {
        let body = [
            mov(1, 1),
            Instruction::Eq {
                dest: 2,
                left: 1,
                right: 1,
            },
            Instruction::SetElement {
                collection: 3,
                index: 2,
                value: 2,
            },
        ];
        assert_eq!(registers_only(&body), vec![0, 0, 0]);
    }

    #[test]
    fn a_jump_empties_the_plan() {
        let body = [mov(1, 2), Instruction::Jump { offset: 0 }];
        assert_eq!(registers_only(&body), vec![0, 0]);
    }

    #[test]
    fn the_last_read_of_a_parameter_takes_it() {
        let constants = strings(&["acc", "x"]);
        let body = [load(1, 0), load(2, 1), load(3, 0), load(4, 1)];
        let plan = plan_of(&body, &["acc", "x"], &constants);
        assert_eq!(plan[0] & flag::VAR, 0);
        assert_eq!(plan[1] & flag::VAR, 0);
        assert_eq!(plan[2] & flag::VAR, flag::VAR);
        assert_eq!(plan[3] & flag::VAR, flag::VAR);
    }

    #[test]
    fn a_name_the_frame_does_not_bind_is_never_taken() {
        let constants = strings(&["outer"]);
        let body = [load(1, 0)];
        assert_eq!(plan_of(&body, &[], &constants)[0] & flag::VAR, 0);
    }

    #[test]
    fn a_local_is_taken_only_when_its_binding_covers_every_read() {
        let constants = strings(&["t", "u"]);
        // `t` is read before the body binds it, so the body may be reading
        // a capture; `u` is bound first.
        let body = [load(1, 0), store(0, 1), store(1, 1), load(2, 0), load(3, 1)];
        let plan = plan_of(&body, &[], &constants);
        assert_eq!(plan[3] & flag::VAR, 0);
        assert_eq!(plan[4] & flag::VAR, flag::VAR);

        // Bound in a scope, read outside it: the outer read is of another
        // binding.
        let body = [
            Instruction::EnterScope {
                scope_type: ScopeType::Flow,
            },
            store(1, 1),
            Instruction::ExitScope,
            load(3, 1),
        ];
        assert_eq!(plan_of(&body, &[], &constants)[3] & flag::VAR, 0);
    }

    #[test]
    fn a_name_called_or_captured_later_is_not_taken() {
        // A call through a bare name finds a local of that name first.
        let constants = strings(&["count"]);
        let body = [load(1, 0), constant(2, 0), call(3, 2, 1, 1)];
        assert_eq!(plan_of(&body, &["count"], &constants)[0] & flag::VAR, 0);

        // A lambda created in the body reads the frame by name.
        let lambda = LambdaInfo::from(crate::lang::bytecode::LambdaParts {
            parameters: vec![],
            instructions: vec![load(1, 0)],
            register_count: 2,
            capture_vars: vec!["acc".to_string()],
            closure_env: Default::default(),
            defining_namespace: String::new(),
            is_lazy_param: false,
            moves: Vec::new(),
            structural_hash_cache: Default::default(),
            defining_frame: None,
            result_params: Vec::new(),
            overloads: None,
        });
        let constants = vec![
            Constant::StringRef("acc".into()),
            Constant::Val(Val::Box(Box::new(lambda))),
        ];
        // Before or after the load, the lambda keeps the name live.
        let body = [constant(2, 1), load(1, 0)];
        assert_eq!(plan_of(&body, &["acc"], &constants)[1] & flag::VAR, 0);
        let body = [load(1, 0), constant(2, 1)];
        assert_eq!(plan_of(&body, &["acc"], &constants)[0] & flag::VAR, 0);
    }

    #[test]
    fn a_name_a_nested_body_reads_without_capturing_is_not_taken() {
        // As the compiler emits it: the name is a Str constant, and the
        // lambda lists no captures, so it reads the frame when it runs.
        let lambda = LambdaInfo::from(crate::lang::bytecode::LambdaParts {
            parameters: vec![],
            instructions: vec![load(1, 0)],
            register_count: 2,
            capture_vars: Vec::new(),
            closure_env: Default::default(),
            defining_namespace: String::new(),
            is_lazy_param: false,
            moves: Vec::new(),
            structural_hash_cache: Default::default(),
            defining_frame: None,
            result_params: Vec::new(),
            overloads: None,
        });
        let constants = vec![
            Constant::Val(Val::from("xs")),
            Constant::Val(Val::Box(Box::new(lambda))),
            Constant::Val(Val::Int(1)),
        ];
        let store = Instruction::StoreVar {
            var_name: 0,
            value: 1,
        };
        // The local is read, and only then is the lambda created.
        let body = [constant(1, 2), store, load(2, 0), constant(3, 1)];
        assert_eq!(plan_of(&body, &[], &constants)[2] & flag::VAR, 0);
        // Without the lambda the same read takes the local.
        assert_eq!(
            plan_of(&body[..3], &[], &constants)[2] & flag::VAR,
            flag::VAR
        );

        // A string inside a collection names nothing.
        let constants = vec![
            Constant::Val(Val::from("xs")),
            Constant::Val(Val::vec(vec![Val::from("xs")])),
            Constant::Val(Val::Int(1)),
        ];
        assert_eq!(plan_of(&body, &[], &constants)[2] & flag::VAR, flag::VAR);
    }

    fn part(dest: RegisterId, object: RegisterId, property: ConstantId) -> Instruction {
        Instruction::DotAccess {
            dest,
            object,
            property,
        }
    }
    fn store(var_name: ConstantId, value: RegisterId) -> Instruction {
        Instruction::StoreVar { var_name, value }
    }

    /// Whether the plan of `body` lets the `LoadVar` at `index`, and the
    /// access after it, take a part out of the variable.
    fn takes_part(body: &[Instruction], constants: &[Constant], index: usize) -> bool {
        let plan = plan_of(body, &["a", "x"], constants);
        let marked = [plan[index], plan[index + 1]].map(|entry| entry & flag::FIELD != 0);
        assert_eq!(marked[0], marked[1], "both or neither: {plan:?}");
        marked[0]
    }

    #[test]
    fn a_part_nothing_reads_again_is_taken() {
        // a.items, then a.count
        let constants = strings(&["a", "x", "items", "count", "$type"]);
        let body = [load(1, 0), part(2, 1, 2), load(3, 0), part(4, 3, 3)];
        assert!(takes_part(&body, &constants, 0));
        // The last read takes the whole variable, or what there is of it.
        let plan = plan_of(&body, &["a", "x"], &constants);
        assert_eq!(plan[2], flag::VAR | flag::FIELD);
        assert_eq!(plan[3] & flag::FIELD, 0);

        // The same part again, or a part that says how the value is read.
        for again in [2, 4] {
            let body = [load(1, 0), part(2, 1, 2), load(3, 0), part(4, 3, again)];
            assert!(!takes_part(&body, &constants, 0));
        }
        let body = [load(1, 0), part(2, 1, 4), load(3, 0), part(4, 3, 3)];
        assert!(!takes_part(&body, &constants, 0));

        // The whole variable, read directly or through the register.
        let body = [load(1, 0), part(2, 1, 2), load(3, 0), mov(4, 3)];
        assert!(!takes_part(&body, &constants, 0));
        let body = [
            load(1, 0),
            part(2, 1, 2),
            load(3, 0),
            part(4, 3, 3),
            mov(5, 3),
        ];
        assert!(!takes_part(&body, &constants, 0));
        let body = [
            load(1, 0),
            part(2, 1, 2),
            mov(5, 1),
            load(3, 0),
            part(4, 3, 3),
        ];
        assert!(!takes_part(&body, &constants, 0));

        // A call through the name.
        let body = [
            load(1, 0),
            part(2, 1, 2),
            constant(9, 0),
            call(3, 9, 2, 1),
            load(3, 0),
            part(4, 3, 3),
        ];
        assert!(!takes_part(&body, &constants, 0));
    }

    #[test]
    fn a_position_and_its_name_are_the_same_part() {
        let mut constants = strings(&["a", "x", "0", "1"]);
        constants.extend([Constant::Val(Val::Int(0)), Constant::Val(Val::Int(1))]);
        let reads = |first, second| {
            let body = [
                load(1, 0),
                part(2, 1, first),
                load(3, 0),
                part(4, 3, second),
            ];
            takes_part(&body, &constants, 0)
        };
        assert!(reads(4, 5));
        assert!(reads(4, 3));
        assert!(!reads(4, 2));
        assert!(!reads(2, 4));
        assert!(!reads(4, 4));
    }

    #[test]
    fn a_part_is_taken_in_a_branch_the_other_reads_do_not_follow() {
        // if(x, {.. a.items .. a.count ..}, a), and a read after the flow.
        let constants = strings(&["a", "x", "items", "count", "branch"]);
        let branch = |condition| Instruction::CondBranchStart {
            branch_name: 4,
            condition,
            skip_target: 0,
        };
        let branch_end = |result| Instruction::CondBranchEnd {
            branch_name: 4,
            result,
        };
        let body = |after: &[Instruction]| {
            let mut body = vec![
                load(1, 1),
                cond_flow(),
                branch(1),
                load(2, 0),
                part(3, 2, 2),
                load(4, 0),
                part(5, 4, 3),
                branch_end(3),
                constant(6, 4),
                branch(6),
                load(7, 0),
                branch_end(7),
                Instruction::EndFlow { dest: 8 },
            ];
            body.extend_from_slice(after);
            takes_part(&body, &constants, 3)
        };
        assert!(body(&[]));
        assert!(body(&[load(9, 0), part(10, 9, 3)]));
        assert!(!body(&[load(9, 0), part(10, 9, 2)]));
        assert!(!body(&[load(9, 0)]));

        // Bound again in a branch: a read there finds the new value, and one
        // after the flow what the first read did.
        let body = [
            load(1, 1),
            load(2, 0),
            part(3, 2, 2),
            cond_flow(),
            branch(1),
            store(0, 3),
            load(4, 0),
            branch_end(4),
            Instruction::EndFlow { dest: 5 },
            load(6, 0),
        ];
        let first = |body: &[Instruction]| plan_of(body, &["a", "x"], &constants)[1];
        assert_eq!(first(&body), 0);
        assert_eq!(first(&body[..9]), flag::VAR);
    }

    #[test]
    fn a_read_after_the_variable_is_bound_again_does_not_count() {
        // a {items: f(a.items), count: a.count}  a
        let constants = strings(&["a", "x", "items", "count"]);
        let body = [
            load(1, 0),
            part(2, 1, 2),
            load(3, 0),
            part(4, 3, 3),
            store(0, 4),
            load(5, 0),
        ];
        assert!(takes_part(&body, &constants, 0));
        // And the last read before the store takes the whole value.
        let last = plan_of(&body, &["a", "x"], &constants)[2];
        assert_eq!(last & flag::VAR, flag::VAR);
    }

    #[test]
    fn a_part_the_map_it_is_spread_into_replaces_is_taken() {
        // {...a, items: f(a.items), count: 1}
        let constants = strings(&["a", "x", "items", "count", "0"]);
        let set = |collection, index, value| Instruction::SetElement {
            collection,
            index,
            value,
        };
        let merge = |dest, source| Instruction::MergeMaps { dest, source };
        let body = |read| {
            vec![
                load(1, 0),
                part(2, 1, read),
                constant(9, 1),
                load(3, 0),
                merge(9, 3),
                constant(4, 3),
                set(9, 4, 5),
                constant(6, 2),
                set(9, 6, 2),
                mov(7, 9),
            ]
        };
        assert!(takes_part(&body(2), &constants, 0));
        assert!(takes_part(&body(3), &constants, 0));
        // The load of the whole may find the part gone.
        let plan = plan_of(&body(2), &["a", "x"], &constants);
        assert_eq!(plan[3], flag::VAR | flag::FIELD);

        // A part the literal doesn't set, or one a position may name.
        assert!(!takes_part(&body(1), &constants, 0));
        let mut positions = body(4);
        positions[7] = constant(6, 4);
        assert!(!takes_part(&positions, &constants, 0));
        // The map, or the source, read before the part is set.
        for (at, reads) in [(5, mov(8, 9)), (5, mov(8, 3)), (9, mov(8, 3))] {
            let mut read = body(2);
            read.insert(at, reads.clone());
            assert!(!takes_part(&read, &constants, 0), "{reads:?} at {at}");
        }
        // Set in another map.
        let mut other = body(2);
        other[8] = set(8, 6, 2);
        assert!(!takes_part(&other, &constants, 0));
    }

    #[test]
    fn a_part_about_to_be_written_is_taken() {
        // a.items f(a.items)  a
        let constants = strings(&["a", "x", "items", "count", "default"]);
        let body = |written, object| {
            [
                load(1, 0),
                part(2, 1, 2),
                Instruction::LoadVarOrDefault {
                    dest: 3,
                    var_name: 0,
                    default_value: 4,
                },
                Instruction::DotSet {
                    object,
                    property: written,
                    value: 2,
                    back: false,
                },
                store(0, 3),
                load(4, 0),
            ]
        };
        assert!(takes_part(&body(2, 3), &constants, 0));
        assert!(!takes_part(&body(3, 3), &constants, 0));
        assert!(!takes_part(&body(2, 5), &constants, 0));
        // A Map has both an Int key and the Str that reads as it.
        let mut positions = constants.clone();
        positions.extend(strings(&["0", "00"]));
        positions.push(Constant::Val(Val::Int(0)));
        for read in 5..8 {
            for written in 5..8 {
                let mut body = body(written, 3);
                body[1] = part(2, 1, read);
                assert_eq!(
                    takes_part(&body, &positions, 0),
                    read == written,
                    "{read} {written}"
                );
            }
        }
        // Not stored under the name: the variable keeps the hole.
        let mut lost = body(2, 3).to_vec();
        lost[4] = store(1, 3);
        assert!(!takes_part(&lost, &constants, 0));
    }

    #[test]
    fn a_call_of_a_local_function_by_id_blocks_variable_takes() {
        let constants = strings(&["acc"]);
        let body = [
            load(1, 0),
            Instruction::CallUserFunction {
                dest: 2,
                function_id: 7,
                args_start: 1,
                args_count: 1,
            },
        ];
        let parameters = vec!["acc".to_string()];
        let local = plan(&body, &parameters, &constants, &|id| id == 7);
        assert_eq!(local[0] & flag::VAR, 0);
        assert_eq!(local[1] & flag::RANGE, flag::RANGE, "registers still move");
        let top_level = plan(&body, &parameters, &constants, &|_| false);
        assert_eq!(top_level[0] & flag::VAR, flag::VAR);
    }
}
