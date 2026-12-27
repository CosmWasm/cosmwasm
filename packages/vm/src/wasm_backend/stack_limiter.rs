//! # Deterministic limit for the call stack.
//!
//! Without this, the only limit for the depth of nested calls is the size of the native stack. How much of it a call takes
//! depends on the code that the compiler generates, and so it differs between CPU architectures. The same call could then
//! overflow the stack on one node and succeed on another.
//!
//! This middleware counts a cost for every open call. It only depends on the Wasm code, so all nodes stop at the same depth.
//! The limit has to be reached before the native stack is full. See [`function_cost`] and [`STACK_LIMIT`].

use std::sync::Mutex;
use wasmer::wasmparser::{BlockType, Operator};
use wasmer::{
    AsStoreMut, ExportIndex, FunctionMiddleware, GlobalInit, GlobalType, Instance,
    LocalFunctionIndex, MiddlewareError, MiddlewareReaderState, ModuleMiddleware, Mutability, Type,
    Value,
};
use wasmer_types::{GlobalIndex, ModuleInfo};

use crate::parsed_wasm::ParsedWasm;

/// The sum of the costs of all calls that are open at the same time, at most.
///
/// Wasmer gives Wasm code a native stack of 1 MiB. The cost of a function is more than the bytes that a call of it
/// takes there, on all architectures. This limit is half of the native stack, which leaves room for changes in
/// the generated code.
///
/// Changes of this value or of [`function_cost`] are consensus breaking and need a bump of `MODULE_SERIALIZATION_VERSION`.
const STACK_LIMIT: u64 = 512 * 1024;

/// What a call costs in addition to its values: the return address, saved registers and alignment.
const COST_PER_CALL: u64 = 256;

/// What a parameter or a local costs. Singlepass uses 8 bytes for every type.
const COST_PER_LOCAL: u64 = 8;

/// What a value on the operand stack costs. Singlepass takes up to 16 bytes for it, since the stack pointer
/// has to stay aligned to 16 bytes on ARM64, and copies it to another 8 bytes if it is an argument of a call.
const COST_PER_OPERAND: u64 = 24;

/// The name of the exported global with what is left of the limit.
const REMAINING_EXPORT: &str = "cosmwasm_stack_remaining";

/// An upper bound for the bytes that one call of the function takes from the native stack.
///
/// `max_operands` is the largest height of the function's operand stack.
fn function_cost(params: usize, locals: usize, max_operands: usize) -> u64 {
    let locals = (params as u64).saturating_add(locals as u64);
    COST_PER_CALL
        .saturating_add(locals.saturating_mul(COST_PER_LOCAL))
        .saturating_add((max_operands as u64).saturating_mul(COST_PER_OPERAND))
}

/// Returns what is left of the limit, or `None` if the module was compiled without a [`StackLimiter`].
pub fn get_remaining_stack(store: &mut impl AsStoreMut, instance: &Instance) -> Option<Value> {
    let global = instance.exports.get_global(REMAINING_EXPORT).ok()?;
    Some(global.get(store))
}

/// Sets what is left of the limit to what [`get_remaining_stack`] returned.
///
/// This is needed after a call failed, because then the functions that were open don't give back their costs.
pub fn set_remaining_stack(store: &mut impl AsStoreMut, instance: &Instance, remaining: Value) {
    instance
        .exports
        .get_global(REMAINING_EXPORT)
        .map(|global| global.set(store, remaining))
        .expect("The global is there, since get_remaining_stack found it")
        .expect("The global is mutable and has the type of the value")
}

/// The module-level middleware that limits the call stack.
///
/// # Panic
///
/// An instance of `StackLimiter` must not be shared among different modules, since it has the costs
/// of one module's functions.
#[derive(Debug)]
pub struct StackLimiter {
    /// The cost of every function defined in the module.
    function_costs: Vec<u64>,
    /// The global with what is left of the limit.
    remaining: Mutex<Option<GlobalIndex>>,
}

impl StackLimiter {
    /// Creates the middleware for the given module, whose functions must have been validated.
    pub fn new(parsed_wasm: &ParsedWasm) -> Self {
        let function_costs = parsed_wasm
            .func_params
            .iter()
            .zip(&parsed_wasm.func_locals)
            .zip(&parsed_wasm.func_max_operands)
            .map(|((params, locals), max_operands)| function_cost(*params, *locals, *max_operands))
            .collect();
        Self {
            function_costs,
            remaining: Mutex::new(None),
        }
    }
}

impl ModuleMiddleware for StackLimiter {
    fn generate_function_middleware(&self, idx: LocalFunctionIndex) -> Box<dyn FunctionMiddleware> {
        Box::new(FunctionStackLimiter {
            is_first_operator: true,
            // A function that wasn't analyzed can't run. This only happens for invalid modules, which don't compile.
            cost: self
                .function_costs
                .get(idx.as_u32() as usize)
                .copied()
                .unwrap_or(STACK_LIMIT + 1),
            remaining: self.remaining.lock().unwrap().unwrap(),
        })
    }

    fn transform_module_info(&self, module_info: &mut ModuleInfo) -> Result<(), MiddlewareError> {
        let mut remaining = self.remaining.lock().unwrap();
        if remaining.is_some() {
            panic!("StackLimiter::transform_module_info: Attempting to use a `StackLimiter` middleware from multiple modules.");
        }
        // The contract can't access this global, since its code was validated without it.
        let index = module_info
            .globals
            .push(GlobalType::new(Type::I64, Mutability::Var));
        module_info
            .global_initializers
            .push(GlobalInit::I64Const(STACK_LIMIT as i64));
        module_info
            .exports
            .insert(REMAINING_EXPORT.to_string(), ExportIndex::Global(index));
        *remaining = Some(index);
        Ok(())
    }
}

/// The function-level middleware that limits the call stack.
#[derive(Debug)]
struct FunctionStackLimiter {
    is_first_operator: bool,
    /// The cost of this function.
    cost: u64,
    remaining: GlobalIndex,
}

impl FunctionStackLimiter {
    /// Code that traps if this function doesn't fit into what is left.
    fn check<'a>(&self) -> [Operator<'a>; 6] {
        [
            Operator::GlobalGet {
                global_index: self.remaining.as_u32(),
            },
            Operator::I64Const {
                value: self.cost as i64,
            },
            Operator::I64LtU,
            Operator::If {
                blockty: BlockType::Empty,
            },
            Operator::Unreachable,
            Operator::End,
        ]
    }

    /// Code that changes what is left. It doesn't touch the operands below.
    fn update<'a>(&self, operator: Operator<'a>) -> [Operator<'a>; 4] {
        [
            Operator::GlobalGet {
                global_index: self.remaining.as_u32(),
            },
            Operator::I64Const {
                value: self.cost as i64,
            },
            operator,
            Operator::GlobalSet {
                global_index: self.remaining.as_u32(),
            },
        ]
    }
}

impl FunctionMiddleware for FunctionStackLimiter {
    fn feed<'a>(
        &mut self,
        operator: Operator<'a>,
        state: &mut MiddlewareReaderState<'a>,
    ) -> Result<(), MiddlewareError> {
        if self.is_first_operator {
            // This also limits functions that don't call others.
            state.extend(self.check());
            self.is_first_operator = false;
        }

        match operator {
            // The function is open during the call. This includes calls of imports, since the host may call the contract
            // again. If the call traps, then the host has to set `remaining` back. See `set_remaining_stack`.
            Operator::Call { .. } | Operator::CallIndirect { .. } => {
                // This can't underflow because of the check at the beginning.
                state.extend(self.update(Operator::I64Sub));
                state.push_operator(operator);
                state.extend(self.update(Operator::I64Add));
            }
            _ => state.push_operator(operator),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{mock_backend, mock_instance_options};
    use crate::wasm_backend::{compile, compile_module, make_compiling_engine};
    use wasmer::{imports, Engine, Module, Store};

    /// The size of the native stack that Wasmer runs Wasm code on.
    const NATIVE_STACK: u64 = 1024 * 1024;

    const GAS: i64 = i64::MAX;
    const GAS_LEFT: &str = "wasmer_metering_remaining_points";

    /// A function that calls itself.
    #[derive(Debug, Clone, Copy)]
    struct Shape {
        /// The type of all values
        ty: &'static str,
        params: usize,
        locals: usize,
        /// How many values stay on the operand stack during the call
        operands: usize,
        indirect: bool,
    }

    const fn shape(ty: &'static str, params: usize, locals: usize, operands: usize) -> Shape {
        Shape {
            ty,
            params,
            locals,
            operands,
            indirect: false,
        }
    }

    const fn indirect(shape: Shape) -> Shape {
        Shape {
            indirect: true,
            ..shape
        }
    }

    const SHAPES: &[Shape] = &[
        shape("i32", 0, 0, 0),
        shape("i64", 1, 0, 0),
        shape("i64", 0, 1, 0),
        shape("i64", 0, 0, 1),
        shape("i32", 7, 3, 5),
        shape("i64", 8, 8, 8),
        shape("f32", 9, 9, 9),
        shape("f64", 16, 16, 16),
        shape("i64", 32, 0, 0),
        shape("f64", 0, 0, 40),
        shape("i32", 100, 0, 0),
        shape("i64", 0, 100, 0),
        shape("i64", 100, 100, 0),
        shape("f64", 100, 100, 100),
        shape("i64", 0, 0, 1000),
        indirect(shape("i64", 0, 0, 0)),
        indirect(shape("i64", 12, 5, 3)),
        indirect(shape("f64", 100, 100, 0)),
    ];

    impl Shape {
        /// `run` calls the function, which then calls itself `depth` times.
        fn wasm(&self) -> Vec<u8> {
            let Shape { ty, .. } = self;
            let params = format!("(param {})", format!("{ty} ").repeat(self.params));
            let locals = format!("(local {})", format!("{ty} ").repeat(self.locals));
            let consts = |n| format!("({ty}.const 1) ").repeat(n);
            let args: Vec<_> = (0..self.params)
                .map(|i| format!("(local.get {i})"))
                .collect();
            let args = args.join(" ");
            let call = if self.indirect {
                "(call_indirect (type $t) (i32.const 0))"
            } else {
                "(call $f)"
            };
            wat::parse_str(format!(
                r#"(module
                (type $t (func {params}))
                (table 1 1 funcref)
                (elem (i32.const 0) $f)
                (global $left (mut i32) (i32.const 0))
                (func $f (type $t) {locals}
                    (if (global.get $left) (then
                        (global.set $left (i32.sub (global.get $left) (i32.const 1)))
                        {operands} {args} {call} {drops})))
                (func (export "run") (param $depth i32)
                    (global.set $left (local.get $depth))
                    {first} (call $f)))"#,
                operands = consts(self.operands),
                drops = "drop ".repeat(self.operands),
                first = consts(self.params),
            ))
            .unwrap()
        }

        fn costs(&self) -> Vec<u64> {
            let wasm = self.wasm();
            let mut parsed = ParsedWasm::parse(&wasm).unwrap();
            parsed.validate_funcs().unwrap();
            StackLimiter::new(&parsed).function_costs
        }
    }

    /// Returns the gas used, or the error's message.
    fn run(module: &Module, engine: &Engine, depth: u32) -> Result<i64, String> {
        let (result, gas_used) = run_with_gas(module, engine, depth);
        result.map(|()| gas_used)
    }

    /// Returns the result, or the error's message, and the gas used in both cases.
    fn run_with_gas(module: &Module, engine: &Engine, depth: u32) -> (Result<(), String>, i64) {
        let mut store = Store::new(engine.clone());
        let instance = Instance::new(&mut store, module, &imports! {}).unwrap();
        let gas_left = instance.exports.get_global(GAS_LEFT).unwrap().clone();
        gas_left.set(&mut store, Value::I64(GAS)).unwrap();
        let run = instance.exports.get_function("run").unwrap().clone();
        let result = run
            .call(&mut store, &[Value::I32(depth as i32)])
            .map(|_| ())
            .map_err(|err| err.message());
        (result, GAS - gas_left.get(&mut store).unwrap_i64())
    }

    /// Returns the largest depth that works, and the error one deeper.
    fn deepest(module: &Module, engine: &Engine) -> (u32, String) {
        let (mut works, mut fails) = (0, 100_000);
        run(module, engine, works).unwrap();
        let mut error = run(module, engine, fails).unwrap_err();
        while fails - works > 1 {
            let depth = (works + fails) / 2;
            match run(module, engine, depth) {
                Ok(_) => works = depth,
                Err(err) => (fails, error) = (depth, err),
            }
        }
        (works, error)
    }

    /// This has the same numbers on every architecture.
    #[test]
    fn depth_only_depends_on_wasm() {
        for (shape, expected) in [
            (shape("i32", 0, 0, 0), 1722),
            (shape("i64", 100, 100, 0), 121),
            (indirect(shape("i64", 12, 5, 3)), 673),
        ] {
            let (module, engine) = compile_module(&shape.wasm(), None).unwrap();
            assert_eq!(deepest(&module, &engine).0, expected, "{shape:?}");
        }
    }

    #[test]
    fn stops_where_the_costs_reach_the_limit() {
        for shape in SHAPES {
            let (module, engine) = compile_module(&shape.wasm(), None).unwrap();
            let (depth, error) = deepest(&module, &engine);
            let costs = shape.costs();
            // `run` is open, and so are depth + 1 calls of the function.
            let expected = (STACK_LIMIT - costs[1]) / costs[0] - 1;
            assert_eq!(depth as u64, expected, "{shape:?}");
            // Not "call stack exhausted", which is what the native stack gives
            assert_eq!(error, "unreachable", "{shape:?}");
        }
    }

    /// If this fails for a new version of Wasmer or a new architecture, then `function_cost` is too low there.
    #[test]
    fn costs_are_more_than_what_the_native_stack_needs() {
        for shape in SHAPES {
            let wasm = shape.wasm();
            // Without a parsed module there is no `StackLimiter`.
            let engine = make_compiling_engine(None, None);
            let module = compile(&engine, &wasm).unwrap();
            let (depth, error) = deepest(&module, &engine);
            assert_eq!(error, "call stack exhausted", "{shape:?}");
            // This many calls of the function didn't fit.
            let needed = NATIVE_STACK / (depth as u64 + 2);
            let cost = shape.costs()[0];
            assert!(cost > needed, "{shape:?} needs {needed}, costs {cost}");
        }
    }

    #[test]
    fn function_that_calls_nothing_is_limited() {
        let wasm = |operands: usize| {
            wat::parse_str(format!(
                r#"(module (func (export "run") (param i32) {} {}))"#,
                "i64.const 1 ".repeat(operands),
                "drop ".repeat(operands)
            ))
            .unwrap()
        };
        // 256 + 8 + 24 * operands has to fit.
        let most = 21_834;
        let (module, engine) = compile_module(&wasm(most), None).unwrap();
        run(&module, &engine, 0).unwrap();
        let (module, engine) = compile_module(&wasm(most + 1), None).unwrap();
        assert_eq!(run(&module, &engine, 0).unwrap_err(), "unreachable");
    }

    #[test]
    fn calls_that_returned_do_not_count() {
        let wasm = wat::parse_str(
            r#"(module
            (func $id (param i32) (result i32) (return (local.get 0)))
            (func (export "run") (param $n i32)
                (loop
                    (local.set $n (i32.sub (call $id (local.get $n)) (i32.const 1)))
                    (br_if 0 (i32.gt_s (local.get $n) (i32.const 0))))))"#,
        )
        .unwrap();
        let (module, engine) = compile_module(&wasm, None).unwrap();
        run(&module, &engine, 100_000).unwrap();
    }

    /// Calls in a loop must not let the frame grow, since the cost of a function doesn't depend on how long it runs.
    #[test]
    fn calls_in_a_loop_do_not_need_more_stack() {
        for (params, operands) in [(0, 0), (4, 4), (12, 0), (12, 12), (100, 0)] {
            for ty in ["i32", "i64", "f64"] {
                let wasm = wat::parse_str(format!(
                    r#"(module
                    (func $f (param {tys}))
                    (func (export "run") (param $n i32)
                        (loop
                            {values} {args} (call $f) {drops}
                            (local.set $n (i32.sub (local.get $n) (i32.const 1)))
                            (br_if 0 (i32.gt_s (local.get $n) (i32.const 0))))))"#,
                    tys = format!("{ty} ").repeat(params),
                    values = format!("({ty}.const 1) ").repeat(operands),
                    args = format!("({ty}.const 1) ").repeat(params),
                    drops = "drop ".repeat(operands),
                ))
                .unwrap();
                let (module, engine) = compile_module(&wasm, None).unwrap();
                let result = run(&module, &engine, 100_000);
                assert!(
                    result.is_ok(),
                    "{ty}, {params} arguments, {operands} operands: {result:?}"
                );
            }
        }
    }

    /// An instance can still be used after a call failed. The calls that were open then must not count any more.
    #[test]
    fn failed_calls_do_not_count() {
        let wasm = wat::parse_str(
            r#"(module
            (memory (export "memory") 1)
            (func $f (param $depth i32)
                (if (i32.eqz (local.get $depth)) (then unreachable))
                (call $f (i32.sub (local.get $depth) (i32.const 1))))
            (func (export "fails") (call $f (i32.const 1000)))
            (func (export "deep") (param $depth i32) (call $g (local.get $depth)))
            (func $g (param $depth i32)
                (if (local.get $depth) (then
                    (call $g (i32.sub (local.get $depth) (i32.const 1)))))))"#,
        )
        .unwrap();
        let (options, memory_limit) = mock_instance_options();
        let mut instance =
            crate::Instance::from_code(&wasm, mock_backend(&[]), options, memory_limit).unwrap();
        for _ in 0..5 {
            instance.call_function0("fails", &[]).unwrap_err();
            instance.call_function0("deep", &[1000.into()]).unwrap();
        }
    }

    #[test]
    fn gas_is_the_same_as_without_limiter() {
        for shape in SHAPES {
            let wasm = shape.wasm();
            let (module, engine) = compile_module(&wasm, None).unwrap();
            let plain_engine = make_compiling_engine(None, None);
            let plain = compile(&plain_engine, &wasm).unwrap();
            // Metering charges for many locals only if it has the parsed module.
            if shape.locals < 30 {
                let used = run(&module, &engine, 10).unwrap();
                assert_eq!(used, run(&plain, &plain_engine, 10).unwrap(), "{shape:?}");
            }
        }
    }

    /// A call that reaches the limit has the same cost on every architecture, and however much deeper it would go.
    #[test]
    fn gas_at_the_limit_only_depends_on_wasm() {
        for (shape, expected) in [
            (shape("i32", 0, 0, 0), 6_540_625),
            (shape("i64", 1, 0, 0), 6_566_845),
            (shape("i32", 7, 3, 5), 4_344_470),
            (shape("i64", 100, 100, 0), 2_875_460),
            (indirect(shape("i64", 12, 5, 3)), 3_801_210),
        ] {
            let (module, engine) = compile_module(&shape.wasm(), None).unwrap();
            let (depth, _) = deepest(&module, &engine);
            for depth in [depth + 1, depth + 2, 100_000] {
                let (result, gas_used) = run_with_gas(&module, &engine, depth);
                assert_eq!(result.unwrap_err(), "unreachable", "{shape:?}");
                assert_eq!(gas_used, expected, "{shape:?} at depth {depth}");
            }
        }
    }
}
