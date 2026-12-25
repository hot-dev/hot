// Random programs that carry their state in a record, run with and without
// the moves that take a part out of a variable (`moves::flag::FIELD`).

use super::run_tests::run_with_std_edited;
use crate::lang::bytecode::{BytecodeProgram, Constant, Instruction, LambdaInfo};
use crate::lang::moves::flag;
use crate::val;
use crate::val::{Val, write_stats};
use std::fmt::Write;
use std::panic::{AssertUnwindSafe, catch_unwind};

/// The parts of the state record: two Vecs, a Map and an Int.
const PARTS: [&str; 4] = ["p", "q", "m", "n"];

/// Writes Hot functions `(a: Map, x: Int): Any` that read and rebuild `a`.
struct Generator {
    seed: u64,
    /// The variables in scope that hold a record, a Vec or an Int.
    records: Vec<String>,
    vecs: Vec<String>,
    ints: Vec<String>,
    names: usize,
}

impl Generator {
    fn new(seed: u64) -> Self {
        Self {
            seed: seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1,
            records: vec!["a".to_string()],
            vecs: Vec::new(),
            ints: vec!["x".to_string()],
            names: 0,
        }
    }

    fn below(&mut self, n: usize) -> usize {
        self.seed ^= self.seed << 13;
        self.seed ^= self.seed >> 7;
        self.seed ^= self.seed << 17;
        (self.seed >> 11) as usize % n
    }

    fn pick(&mut self, from: &[String]) -> String {
        from[self.below(from.len())].clone()
    }

    fn name(&mut self, prefix: &str) -> String {
        self.names += 1;
        format!("{prefix}{}", self.names)
    }

    /// Run `write` with what it binds out of scope afterwards.
    fn scoped<T>(&mut self, write: impl FnOnce(&mut Self) -> T) -> T {
        let marks = (self.records.clone(), self.vecs.clone(), self.ints.clone());
        let written = write(self);
        (self.records, self.vecs, self.ints) = marks;
        written
    }

    fn record_name(&mut self) -> String {
        // Mostly the state itself: a part moves only out of a variable that
        // is read again.
        if self.below(4) > 0 {
            "a".to_string()
        } else {
            let records = self.records.clone();
            self.pick(&records)
        }
    }

    fn int(&mut self, depth: usize) -> String {
        let depth = depth.saturating_sub(1);
        match self.below(if depth == 0 { 4 } else { 11 }) {
            0 | 1 => {
                let ints = self.ints.clone();
                self.pick(&ints)
            }
            2 => format!("{}.n", self.record_name()),
            3 => format!("{}", self.below(5)),
            4 => format!("add({}, {})", self.int(depth), self.int(depth)),
            5 | 6 => format!("length({})", self.vec(depth)),
            7 => format!("length({})", self.map(depth)),
            // Fails for some items, part-way through what holds it.
            8 => format!("if(eq({}, 3), fail(\"three\"), {})", self.int(depth), self.int(depth)),
            // A halt that is contained, and goes on with the variables.
            9 => format!(
                "if(is-err(::hot::internal::exec/contain(() {{ concat({}, [fail(\"no\")]) }})), 1, 0)",
                self.vec(depth)
            ),
            _ => format!("reduce({}, (s, y) {{ add(s, {}) }}, 0)", self.vec(depth), {
                self.scoped(|this| {
                    this.ints.extend(["s".to_string()]);
                    this.int(depth)
                })
            }),
        }
    }

    fn test(&mut self, depth: usize) -> String {
        match self.below(3) {
            0 => format!("gt({}, {})", self.int(depth), self.int(depth)),
            1 => format!("is-empty({})", self.vec(depth)),
            _ => format!("eq(mod({}, 2), 0)", self.int(depth)),
        }
    }

    fn vec(&mut self, depth: usize) -> String {
        let depth = depth.saturating_sub(1);
        let part = ["p", "q"][self.below(2)];
        match self.below(if depth == 0 { 4 } else { 12 }) {
            0 | 1 => format!("{}.{part}", self.record_name()),
            2 if !self.vecs.is_empty() => {
                let vecs = self.vecs.clone();
                self.pick(&vecs)
            }
            2 | 3 => format!("get({}, \"{part}\")", self.record_name()),
            4 | 5 => format!("concat({}, [{}])", self.vec(depth), self.int(depth)),
            6 => format!("[...{}, {}]", self.vec(depth), self.int(depth)),
            7 => format!("concat({}, {})", self.vec(depth), self.vec(depth)),
            8 => format!(
                "if({}, {}, {})",
                self.test(depth),
                self.vec(depth),
                self.vec(depth)
            ),
            9 => format!("map({}, (y) {{ add(y, {}) }})", self.vec(depth), self.int(depth)),
            10 => format!("push({}, {})", self.vec(depth), self.int(depth)),
            _ => format!("or({}, {})", self.vec(depth), self.vec(depth)),
        }
    }

    fn map(&mut self, depth: usize) -> String {
        let depth = depth.saturating_sub(1);
        match self.below(if depth == 0 { 2 } else { 6 }) {
            0 | 1 => format!("{}.m", self.record_name()),
            2 | 3 => format!(
                "assoc({}, `k${{mod({}, 4)}}`, {})",
                self.map(depth),
                self.int(depth),
                self.int(depth)
            ),
            4 => format!("{{...{}, k1: {}}}", self.map(depth), self.int(depth)),
            _ => format!("{{k0: {}, k2: {}}}", self.int(depth), self.int(depth)),
        }
    }

    fn part(&mut self, part: &str, depth: usize) -> String {
        match part {
            "p" | "q" => self.vec(depth),
            "m" => self.map(depth),
            _ => self.int(depth),
        }
    }

    fn record(&mut self, depth: usize) -> String {
        let depth = depth.saturating_sub(1);
        match self.below(if depth == 0 { 1 } else { 13 }) {
            0 => self.record_name(),
            1..=4 => {
                let mut parts = PARTS;
                for last in (1..parts.len()).rev() {
                    parts.swap(last, self.below(last + 1));
                }
                self.literal(String::new(), &parts, depth)
            }
            5..=8 => {
                let mut parts = PARTS;
                let first = self.below(PARTS.len());
                parts.rotate_left(first);
                let count = 1 + self.below(3);
                let spread = format!("...{}, ", self.record(depth.min(1)));
                self.literal(spread, &parts[..count], depth)
            }
            9 => {
                let part = PARTS[self.below(4)];
                format!(
                    "assoc({}, \"{part}\", {})",
                    self.record(depth),
                    self.part(part, depth)
                )
            }
            10 => {
                let part = PARTS[self.below(4)];
                format!("merge({}, {{{part}: {}}})", self.record(depth), self.part(part, depth))
            }
            11 => format!("bump({}, {})", self.record(depth), self.int(depth)),
            _ => format!(
                "if({}, {}, {})",
                self.test(depth),
                self.record(depth),
                self.record(depth)
            ),
        }
    }

    fn literal(&mut self, spread: String, parts: &[&str], depth: usize) -> String {
        let entries: Vec<_> = parts
            .iter()
            .map(|part| format!("{part}: {}", self.part(part, depth)))
            .collect();
        format!("{{{spread}{}}}", entries.join(", "))
    }

    /// Bindings, deep writes and shadowings before a body's result.
    fn statements(&mut self, count: usize, depth: usize) -> String {
        let mut body = String::new();
        for _ in 0..count {
            let line = match self.below(9) {
                0 | 1 => {
                    let value = self.vec(depth);
                    let name = self.name("v");
                    self.vecs.push(name.clone());
                    format!("{name} {value}")
                }
                2 => {
                    let value = self.int(depth);
                    let name = self.name("i");
                    self.ints.push(name.clone());
                    format!("{name} {value}")
                }
                3 => {
                    let value = self.record(depth);
                    let name = self.name("r");
                    self.records.push(name.clone());
                    format!("{name} {value}")
                }
                4 | 5 => format!("a {}", self.record(depth)),
                6 => format!("a.{}[] {}", ["p", "q"][self.below(2)], self.int(depth)),
                7 => {
                    let part = PARTS[self.below(4)];
                    format!("a.{part} {}", self.part(part, depth))
                }
                _ => {
                    let value = self.vec(depth);
                    let name = self.name("f");
                    // A closure over the state, called at once.
                    let called = self.name("v");
                    self.vecs.push(called.clone());
                    format!("{name} (y) {{ concat({value}, [y]) }}\n    {called} {name}(1)")
                }
            };
            let _ = writeln!(body, "    {line}");
        }
        body
    }

    fn function(&mut self, name: &str) -> String {
        let count = self.below(4);
        let statements = self.statements(count, 2);
        match self.below(4) {
            0 => {
                let arms: Vec<_> = (0..2)
                    .map(|_| {
                        let test = self.test(2);
                        self.scoped(|this| {
                            let count = this.below(2);
                            let body = this.statements(count, 2);
                            format!("        {test} => {{\n{body}        {}\n        }}\n", this.record(3))
                        })
                    })
                    .collect();
                format!(
                    "{name} fn (a: Any, x: Int): Any {{\n{statements}    cond {{\n{}        => {{ {} }}\n    }}\n}}\n",
                    arms.concat(),
                    self.record(3)
                )
            }
            _ => format!(
                "{name} fn (a: Any, x: Int): Any {{\n{statements}    {}\n}}\n",
                self.record(4)
            ),
        }
    }
}

/// A program that runs `count` generated functions: once on a value others
/// hold, as a reducer, as a reducer of a constructed value, and as the step
/// of a tail-recursive loop.
fn program(seed: u64, count: usize) -> String {
    let mut source = String::from(
        r#"::hot::test::field-moves-generated ns
S type { p: Vec, q: Vec, m: Map, n: Int }
push fn (xs: Vec, x: Int): Vec { [...xs, x] }
bump fn (r: Any, i: Int): Any { {...r, p: concat(r.p, [i]), n: add(r.n, 1)} }
fresh fn (i: Int): Map { {p: [i, 1], q: [i], m: {k0: i}, n: i} }
loop fn (f: Fn, i: Int, a: Any): Any { if(gte(i, 5), a, loop(f, add(i, 1), f(a, i))) }
drive fn (f: Fn): Vec {
    z fresh(4)
    held [z]
    once ::hot::internal::exec/contain(() { f(z, 1) })
    folded ::hot::internal::exec/contain(() { reduce([0, 1, 2, 4], f, fresh(0)) })
    typed ::hot::internal::exec/contain(() { reduce([0, 1, 2], f, S(fresh(0))) })
    looped ::hot::internal::exec/contain(() { loop(f, 0, fresh(1)) })
    [z, held, once, folded, typed, looped]
}
"#,
    );
    let mut calls = Vec::new();
    for index in 0..count {
        let name = format!("g{index}");
        source += &Generator::new(seed * 1000 + index as u64).function(&name);
        calls.push(format!("drive({name})"));
    }
    let _ = write!(source, "[{}]", calls.join(",\n "));
    source
}

/// Clear `bits` from every plan of `program`.
fn without(program: &mut BytecodeProgram, bits: u8) {
    let clear = |moves: &mut Vec<u8>| moves.iter_mut().for_each(|entry| *entry &= !bits);
    for function in &mut program.functions {
        clear(&mut function.moves);
    }
    for constant in &mut program.constants {
        if let Constant::Val(Val::Box(boxed)) = constant
            && let Some(lambda) = boxed.as_any_mut().downcast_mut::<LambdaInfo>()
        {
            clear(&mut lambda.code_mut().moves);
        }
    }
}

/// Have every access to a part of a variable take it, whatever reads it
/// later: a plan that is wrong.
fn take_every_part(program: &mut BytecodeProgram) {
    for function in &mut program.functions {
        for (index, pair) in function.instructions.windows(2).enumerate() {
            if let [
                Instruction::LoadVar { dest, .. },
                Instruction::DotAccess { object, .. },
            ] = pair
                && dest == object
                && let Some(entries) = function.moves.get_mut(index..index + 2)
                && entries[1] & flag::FIRST != 0
            {
                entries.iter_mut().for_each(|entry| *entry |= flag::FIELD);
            }
        }
    }
}

#[test]
fn moving_a_part_out_of_a_variable_changes_no_result() {
    let seeds = std::env::var("HOT_FIELD_MOVES_SEEDS")
        .ok()
        .and_then(|seeds| seeds.parse().ok())
        .unwrap_or(6);
    let off = || Some(val!({"jit": {"mode": "off"}}));
    let mut marked = 0;
    let mut noticed = 0;
    for seed in 1..=seeds {
        let source = program(seed, 40);
        if let Ok(dir) = std::env::var("HOT_FIELD_MOVES_DUMP") {
            std::fs::write(format!("{dir}/{seed}.hot"), &source).expect("dump");
        }
        let run = |conf, bits: u8| {
            let mut count = 0;
            let result = run_with_std_edited(&source, conf, false, false, |program| {
                count = program
                    .functions
                    .iter()
                    .flat_map(|function| &function.moves)
                    .filter(|entry| **entry & flag::FIELD != 0)
                    .count();
                without(program, bits);
            });
            let result = result.unwrap_or_else(|error| panic!("seed {seed}: {error}\n{source}"));
            let Val::Vec(results) = &result else {
                panic!("seed {seed}: {result:?}");
            };
            let results: Vec<_> = results.iter().map(|result| format!("{result:?}")).collect();
            (results, count)
        };
        let (expected, count) = run(off(), !0);
        marked += count;
        for (label, conf, bits) in [
            ("interpreter without field moves", off(), flag::FIELD),
            ("interpreter", off(), 0),
            ("default", None, 0),
            ("compiled at once", Some(val!({"jit": {"threshold": 1}})), 0),
        ] {
            let (results, _) = run(conf, bits);
            for (index, (result, expected)) in results.iter().zip(&expected).enumerate() {
                assert_eq!(result, expected, "seed {seed}, g{index}, {label}:\n{source}");
            }
        }
        // The programs read enough again to tell a wrong plan, which a debug
        // build panics on.
        let wrong = catch_unwind(AssertUnwindSafe(|| {
            run_with_std_edited(&source, off(), false, false, take_every_part)
        }));
        noticed += u64::from(match wrong {
            Ok(Ok(Val::Vec(results))) => results
                .iter()
                .zip(&expected)
                .any(|(result, expected)| format!("{result:?}") != *expected),
            _ => true,
        });
    }
    // Two entries for each part moved.
    assert!(marked > 30 * seeds as usize, "only {marked} entries marked");
    assert!(noticed > 0, "no program told a wrong plan from a right one");
}

/// What running `source`, with `bits` cleared from its plans, wrote (see
/// `write_stats`).
fn writes(source: &str, conf: Option<Val>, bits: u8) -> (usize, usize) {
    let before = write_stats::counts();
    run_with_std_edited(source, conf, false, false, |program| without(program, bits)).expect("run");
    let after = write_stats::counts();
    (after.0 - before.0, after.1 - before.1)
}

/// Replacing an entry of a large map copies the map as often as the steps
/// must, once for each that leaves the old one in use, whatever holds the map
/// while the entry is read.
#[test]
fn a_shared_map_is_not_copied_for_a_part_read_from_it() {
    const STEPS: usize = 300;
    const SIZES: [usize; 2] = [500, 4000];
    // What the steps do to `big`, and whether each needs a map of its own.
    let shapes = [
        (
            "a parameter",
            false,
            "reduce(range(300), (s, i) { {...s, total: add(s.total, 1)} }, big)",
        ),
        (
            "a collection in a parameter",
            false,
            "reduce(range(300), (s, i) { {...s, items: concat(s.items, [i])} }, big)",
        ),
        (
            "a local",
            false,
            "reduce(range(300), (m, i) { s m\n {...s, total: add(s.total, 1), n: s.items} }, big)",
        ),
        (
            "a map others held at first",
            false,
            "[reduce(range(300), (s, i) { {...s, total: add(s.total, 1)} }, big).total, big.total]",
        ),
        (
            "a captured variable",
            true,
            "map(range(300), (i) { get({...big, total: add(big.total, i)}, \"total\") })",
        ),
        (
            "a collection in a captured variable",
            true,
            "map(range(300), (i) { get({...big, items: concat(big.items, [i])}, \"items\") })",
        ),
        (
            "a local read again",
            true,
            "map(range(300), (i) { s big\n t {...s, total: add(s.total, i)}\n [t.total, length(s)] })",
        ),
        (
            "a field of a record",
            true,
            "reduce(range(300), (a, i) { {...a, in: {...a.in, total: add(a.in.total, 1)}} }, {in: big})",
        ),
    ];
    const RUN_TO_RUN: usize = 200_000;
    for conf in [
        Some(val!({"jit": {"mode": "off"}})),
        None,
        Some(val!({"jit": {"threshold": 1}})),
    ] {
        for (name, own_map, steps) in &shapes {
            let [small, large] = SIZES.map(|size| {
                let source = format!(
                    "::t ns\nrun fn (big: Map): Any {{ {steps} }}\n\
                     length(Str(run({{...zipmap(range({size}), range({size})), total: 0, items: []}})))"
                );
                writes(&source, conf.clone(), 0).1
            });
            let needed = usize::from(*own_map) * STEPS * (SIZES[1] - SIZES[0]);
            assert!(
                large <= small + needed + RUN_TO_RUN,
                "{name} under {conf:?}: copied {small} items for a small map, {large} for a large one"
            );
        }
    }
}

/// Code other than the body whose plan it is reads a frame by name: what it
/// finds there is whole.
#[test]
fn code_that_reads_a_frame_by_name_finds_it_whole() {
    let bodies = [
        // A function that captures the variable, declared before the part is
        // read, after it, and after a closure that calls it.
        (
            "g fn (y: Int): Any { concat(a.p, [y]) }\n b concat(a.p, [1])\n [b, g(2), a.n]",
            "[[1, 1], [1, 2], 3]",
        ),
        (
            "h () { g(5) }\n b concat(a.p, [1])\n g fn (y: Int): Any { concat(a.p, [y]) }\n [b, h(), g(2), a.n]",
            "[[1, 1], [1, 5], [1, 2], 3]",
        ),
        (
            "go fn (k: Int): Any { if(gt(k, 2), a.p, go(add(k, 1))) }\n b concat(a.p, [1])\n [b, go(0), a.n]",
            "[[1, 1], [1], 3]",
        ),
        // A type's constructor.
        (
            "T type { v: Vec } fn (x: Int): T { T({v: concat(a.p, [x])}) }\n b concat(a.p, [1])\n [b, T(4).v, a.n]",
            "[[1, 1], [1, 4], 3]",
        ),
        // Closures, lazy arguments, a pipe and a parallel flow's branches.
        ("b concat(a.p, [1])\n h () { a.p }\n [b, h(), a.n]", "[[1, 1], [1], 3]"),
        (
            "b concat(a.p, [1])\n [b, or(false, a.p), if(gt(a.n, 0), a.p, []), a.n]",
            "[[1, 1], [1], [1], 3]",
        ),
        (
            "b concat(a.p, [1])\n c [1, 2] |> map((x) { add(x, length(a.p)) })\n [b, c, a.n]",
            "[[1, 1], [2, 3], 3]",
        ),
        (
            "b concat(a.p, [1])\n r: All<Map> parallel { x concat(a.p, [7]) y concat(a.q, [8]) }\n [b, r, a.n]",
            "[[1, 1], {x: [1, 7], y: [2, 8]}, 3]",
        ),
    ];
    for (body, expected) in bodies {
        let source = format!(
            "::t ns\nf fn (a: Any): Any {{\n {body}\n}}\n\
             eq([{expected}, {expected}], map([0, 1], (i) {{ f({{p: [1], q: [2], n: 3}}) }}))"
        );
        for conf in [
            Some(val!({"jit": {"mode": "off"}})),
            None,
            Some(val!({"jit": {"threshold": 1}})),
        ] {
            let same = run_with_std_edited(&source, conf.clone(), false, false, |_| {});
            assert_eq!(same, Ok(Val::Bool(true)), "under {conf:?}:\n{source}");
        }
    }
}

/// A call kept in meta reads the frame it runs in, which no plan knows of. It
/// fails when that has given up what it names, and never reads the hole.
#[test]
fn a_call_kept_in_meta_never_reads_a_moved_part() {
    let source = r#"::t ns
f meta {part: concat(q.p, [0])} fn () { 1 }
g fn (i: Int): Any {
    q {p: concat([], [i]), n: 2}
    a concat(q.p, [9])
    m ::hot::meta/get(f)
    [a, first([m.part]), q.n]
}
g(1)"#;
    let off = Some(val!({"jit": {"mode": "off"}}));
    // A debug build panics.
    let run = catch_unwind(AssertUnwindSafe(|| {
        run_with_std_edited(source, off, false, true, |_| {})
    }));
    if let Ok(result) = run {
        let error = result.expect_err("the call reads what was moved");
        assert!(error.contains("variable 'q' was read after"), "{error}");
    }
}

/// Building 6,000 items in a part of the state a loop carries copies no more
/// than building 2,000 does, whatever the step reads after the part.
#[test]
fn a_part_of_the_state_is_written_in_place() {
    let reduce = |step: &str, initial: &str, items: &str| {
        format!("run fn (n: Int): Vec {{ reduce(range(n), (a, x) {{ {step} }}, {initial}){items} }}")
    };
    let state = "{items: [], count: 0}";
    let builders = [
        (
            "read before another part",
            reduce(
                "{items: concat(a.items, [x]), count: add(a.count, 1)}",
                state,
                ".items",
            ),
        ),
        (
            "in a spread",
            reduce(
                "{...a, items: [...a.items, x], count: add(a.count, 1)}",
                state,
                ".items",
            ),
        ),
        (
            "beside another part that grows",
            reduce(
                "{items: concat(a.items, [x]), seen: assoc(a.seen, x, true)}",
                "{items: [], seen: {}}",
                ".items",
            ),
        ),
        (
            "of a Vec",
            reduce("[concat(a[0], [x]), add(a[1], 1)]", "[[], 0]", "[0]"),
        ),
        (
            "assigned to",
            reduce("a.items concat(a.items, [x])\n a", state, ".items"),
        ),
        (
            "of a name bound again",
            reduce(
                "a {...a, items: concat(a.items, [x])}\n a {...a, count: add(a.count, 1)}\n a",
                state,
                ".items",
            ),
        ),
        (
            "in one branch",
            reduce(
                "if(gte(x, 0), {items: concat(a.items, [x]), count: a.count}, a)",
                state,
                ".items",
            ),
        ),
        (
            "of a constructed value",
            r#"Bag type { items: Vec, count: Int }
step fn (a: Bag, x: Int): Bag { Bag({items: concat(a.items, [x]), count: add(a.count, 1)}) }
run fn (n: Int): Vec { reduce(range(n), step, Bag({items: [], count: 0})).items }"#
                .to_string(),
        ),
        (
            "in a tail call",
            r#"step fn (s: Map): Map {
    if(gte(s.i, s.n), s, step({i: add(s.i, 1), n: s.n, items: [...s.items, s.i]}))
}
run fn (n: Int): Vec { step({i: 0, n: n, items: []}).items }"#
                .to_string(),
        ),
    ];
    // What both builds copy while the state is small varies a little from
    // run to run. A copy at every write of the 4,000 further items would be
    // some sixteen million.
    const RUN_TO_RUN: usize = 200_000;
    for conf in [
        Some(val!({"jit": {"mode": "off"}})),
        None,
        Some(val!({"jit": {"threshold": 1}})),
    ] {
        for (name, body) in &builders {
            let program = |n: usize| format!("::t ns\n{body}\nlength(run({n}))");
            let small = writes(&program(2000), conf.clone(), 0);
            let large = writes(&program(6000), conf.clone(), 0);
            assert!(
                large.1 <= small.1 + RUN_TO_RUN,
                "{name} under {conf:?}: the items copied grew with the state, from {small:?} to {large:?}"
            );
            assert!(
                large.0 >= small.0 + 3900,
                "{name} under {conf:?}: writes in place did not grow, from {small:?} to {large:?}"
            );
        }
        // Without the move, some eighteen million: the counts can tell.
        let program = format!("::t ns\n{}\nlength(run(6000))", builders[0].1);
        let copying = writes(&program, conf.clone(), flag::FIELD);
        assert!(copying.1 > 10_000_000, "under {conf:?}: {copying:?}");
    }
}
