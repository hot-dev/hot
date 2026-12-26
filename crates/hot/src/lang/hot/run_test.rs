// Tests for run/exec control functionality (fail and cancel functions)

#[cfg(test)]
mod run_tests {
    use crate::lang::bytecode::Instruction;
    use crate::lang::compiler::Compiler;
    use crate::lang::parser;
    use crate::lang::runtime::jit_hof::{PipelinePlan, detect_compilable_pipelines};
    use crate::lang::runtime::vm::VirtualMachine;
    use crate::val;
    use crate::val::Val;
    use std::sync::Arc;

    #[test]
    fn collection_members_of_mixed_unions_are_checked_and_kept() {
        let source = r#"::t ns
Other type { name: Str }
Numbers type { values: Vec<Int> | Other }
Lookup type { values: Map<Str, Int> | Other }
EitherList type { values: Vec<Int> | Vec<Str> | Other }
probe fn (data: Any): Vec {
    [is-err(Numbers({values: data})), is-err(Lookup({values: data})),
     is-err(EitherList({values: data}))]
}
all fn (): Vec {
    [probe([1, "bad"]), probe([1, 2]), probe(["a", "b"]),
     probe({a: 1}), probe({name: "valid record"}),
     probe({a: "bad"}), probe(null),
     Numbers({values: [1.0, 2]}).values]
}
all()
all()"#;
        assert_same_with_and_without_jit(source, &val!([
            [true, true, true], [false, true, false], [true, true, false],
            [true, false, true], [false, false, false],
            [true, true, true], [true, true, true], [1, 2]
        ]));
    }

    #[test]
    fn generic_map_members_wait_for_record_members() {
        let source = r#"::t ns
Other type { name: Str }
Pet type { name: Str }
Strict type { values: Map<Str, Str> | Other }
Reversed type { values: Other | Map<Str, Str> }
Loose type { values: Map<Str, Any> | Other }
Nullable type { values: Map<Str, Str>? | Other }
Plain type { values: Map | Other }
Both type { values: Map<Str, Str> | Other | Pet }
all fn (): Vec {
    record {name: "x"}
    colors {color: "red"}
    [is-type(Strict({values: record}).values, Other),
     is-type(Reversed({values: record}).values, Other),
     is-type(Loose({values: record}).values, Other),
     is-type(Nullable({values: record}).values, Other),
     eq(Strict({values: colors}).values, colors),
     eq(Reversed({values: colors}).values, colors),
     eq(Loose({values: {a: 1}}).values, {a: 1}),
     is-err(Strict({values: {a: 1}})),
     is-err(Both({values: record})),
     eq(Plain({values: record}).values, record)]
}
all()
all()"#;
        assert_same_with_and_without_jit(
            source,
            &val!([true, true, true, true, true, true, true, true, true, true]),
        );
    }

    #[test]
    fn failed_map_keys_leave_the_check_path_as_they_found_it() {
        let cases = [
            // The first entry passes its second member after the first
            // member refused its key.
            (
                r#"::t ns
K type { m: Vec<Map<Str, Int> | Map<Int, Str>> }
K({m: [assoc({}, 7, "ok"), {a: "bad"}]})"#,
                val!(["m", 1, "a"]),
                "at `m[1].a` expected Int, got Str",
            ),
            (
                r#"::t ns
K type { m: Map<Str, Int> | Map<Int, Str> }
K({m: assoc({}, 7, 8)})"#,
                val!(["m", 7]),
                "at `m[7]` expected Str, got Int",
            ),
        ];
        for (source, path, message) in cases {
            for conf in [None, Some(crate::val!({"jit": {"threshold": 1}}))] {
                let out = compile_and_run_with_std_conf(source, conf).unwrap();
                assert!(out.is_err(), "{out:?}");
                let violation = out.get("$val").unwrap().get("$val").unwrap();
                assert_eq!(violation.get("path").unwrap(), path);
                let text = violation.get("message").unwrap().to_string();
                assert!(text.contains(message), "{text}");
            }
        }
    }

    /// `call` and `apply` run a function, so an overflow kept from before
    /// them halts only where it is consumed, after the function has run, as
    /// the interpreter does. Here the function halts first.
    #[test]
    fn a_kept_overflow_waits_for_the_function_call_runs() {
        for via in ["call(::t/notify)", "apply([], ::t/notify)"] {
            let source = format!(
                r#"::t ns
notify fn (): Int {{ if(is-some(::hot::ctx/get("armed")), fail("notified"), 0) }}
f fn (a: Int, b: Int): Int {{
    s add(a, b)
    ignored {via}
    mul(s, 2)
}}
warm f(1, 2)
armed ::hot::ctx/set("armed", true)
f(9223372036854775807, 1)"#
            );
            for conf in [
                Some(crate::val!({"jit": {"mode": "off"}})),
                Some(crate::val!({"jit": {"threshold": 1}})),
            ] {
                let error = compile_and_run_with_std_conf(&source, conf.clone())
                    .expect_err("notify halts");
                assert!(error.contains("notified"), "{via} {conf:?}: {error}");
            }
        }
    }

    #[test]
    fn number_keyed_maps_take_the_keys_json_gives_them() {
        let source = r#"::t ns
Counts type { counts: Map<Int, Int> }
Prices type { prices: Map<Dec, Str> }
Named type { counts: Map<Str, Int> }
Positive type Int where gt(%, 0)
PositiveKeys type { counts: Map<Positive, Int> }
all fn (): Vec {
    [keys(Counts({counts: from-json("{\"1\": 2}")}).counts),
     eq(keys(Prices({prices: {"1.5": "a"}}).prices), [1.5]),
     keys(Named({counts: {"1": 2}}).counts),
     keys(PositiveKeys({counts: {"1": 2}}).counts),
     is-err(PositiveKeys({counts: {"0": 2}})),
     is-err(Counts({counts: {"1.5": 2}})),
     is-err(Counts({counts: {"01": 2}})),
     is-err(Counts({counts: {"+1": 2}})),
     is-err(Counts({counts: {one: 2}})),
     is-err(Counts({counts: {"1": 2, "1.0": 3}}))]
}
all()
all()"#;
        assert_same_with_and_without_jit(
            source,
            &val!([[1], true, ["1"], [1], true, true, true, true, true, true]),
        );
    }

    #[test]
    fn maps_of_valid_keys_stay_on_the_fast_path_and_others_are_refused() {
        let source = r#"::t ns
Foo type { a: Int }
Any-values type { m: Map<Str, Any> }
Str-values type { m: Map<Str, Str> }
Int-keys type { m: Map<Int, Any> }
Dec-keys type { m: Map<Dec, Str> }
Custom type { m: Map<Any, Foo> }
Whatever type { m: Map<Any, Any> }
all fn (): Vec {
    numbered assoc({}, 7, "x")
    // Not a literal, so `hot check` leaves the bad field to the runtime.
    text "x"
    [eq(Any-values({m: {a: 1, b: "x"}}).m, {a: 1, b: "x"}),
     is-err(Any-values({m: numbered})),
     eq(Str-values({m: {a: "x"}}).m, {a: "x"}),
     is-err(Str-values({m: numbered})),
     is-err(Str-values({m: {a: 1}})),
     eq(keys(Int-keys({m: numbered}).m), [7]),
     eq(keys(Int-keys({m: {"7": "x"}}).m), [7]),
     eq(keys(Dec-keys({m: numbered}).m), [7.0]),
     eq(Custom({m: {x: {a: 1}}}).m, {x: Foo({a: 1})}),
     eq(Whatever({m: numbered}).m, numbered),
     is-err(Whatever({m: text}))]
}
all()
all()"#;
        assert_same_with_and_without_jit(
            source,
            &val!([
                true, true, true, true, true, true, true, true, true, true, true
            ]),
        );
    }

    #[test]
    fn converted_map_keys_collide_in_either_order() {
        let source = r#"::t ns
Counts type { m: Map<Int, Str> }
all fn (): Vec {
    [is-err(Counts({m: assoc({"1": "a"}, 1, "b")})),
     is-err(Counts({m: assoc(assoc({}, 1, "a"), "1", "b")})),
     get(Counts({m: assoc({"1": "a"}, 2, "b")}).m, 2)]
}
all()
all()"#;
        assert_same_with_and_without_jit(source, &val!([true, true, "b"]));
    }

    #[test]
    fn optional_collections_are_checked_once_and_still_converted() {
        let source = r#"::t ns
Other type { name: Str }
Field type { xs: Vec<Dec>? }
Member type { xs: Vec<Dec>? | Other }
Shape enum { Many(Vec<Dec>?) }
all fn (): Vec {
    [eq(Field({xs: [1]}).xs, [1.0]),
     eq(Field({xs: null}).xs, null),
     is-err(Field({xs: ["x"]})),
     eq(Member({xs: [1]}).xs, [1.0]),
     is-type(Member({xs: {name: "x"}}).xs, Other),
     is-err(Member({xs: ["x"]})),
     is-err(Shape.Many(["x"]))]
}
all()
all()"#;
        assert_same_with_and_without_jit(
            source,
            &val!([true, true, true, true, true, true, true]),
        );
    }

    #[test]
    fn map_fields_validate_keys_without_losing_converted_entries() {
        let source = r#"::t ns
Counts type { counts: Map<Str, Int> }
Numeric type { counts: Map<Int, Int> }
Loose type { counts: Map<Any, Int> }
Optional type { counts: Map<Str, Int>? }
Positive type Int where gt(%, 0)
PositiveKeys type { counts: Map<Positive, Int> }
probe fn (data: Any): Vec {
    [is-err(Counts({counts: data})), is-err(Numeric({counts: data})),
     is-err(Loose({counts: data})), is-err(Optional({counts: data}))]
}
all fn (): Vec {
    [probe({a: 2}), probe(assoc({}, 1, 2)), probe(assoc({}, 1.0, 2)),
     probe(assoc(assoc({}, 1, 2), 1.0, 3)), probe(null),
     keys(Numeric({counts: assoc({}, 1.0, 2)}).counts),
     is-err(PositiveKeys({counts: assoc({}, 0, 2)})),
     is-ok(PositiveKeys({counts: assoc({}, 1, 2)}))]
}
all()
all()"#;
        assert_same_with_and_without_jit(source, &val!([
            [false, true, false, false], [true, false, false, true],
            [true, false, false, true], [true, true, false, true],
                [true, true, true, false], [1], true, true
        ]));
    }

    #[test]
    fn inline_refinements_resolve_named_numeric_bases() {
        let source = r#"::numbers ns
Money type Dec
::t ns
::n ::numbers
Amount ::numbers/Money
positive fn (x: Amount where gt(%, 0)): Bool { true }
qualified fn (x: ::n/Money where gt(%, 0)): Bool { true }
probe fn (): Vec {
    [positive(::n/Money(5.0)), qualified(::n/Money(5.0)),
     is-err(positive(::n/Money(-5.0))), is-err(qualified(::n/Money(-5.0)))]
}
// Top-level calls must check too: body inference alone suppresses some errors.
positive(::n/Money(5.0))
qualified(::n/Money(5.0))
probe()
probe()"#;
        assert_same_with_and_without_jit(source, &val!([true, true, true, true]));
    }

    /// Helper to compile and execute Hot code without `hot-std`. Uses
    /// `compile_program_unchecked` because the synthetic source has no
    /// stdlib loaded and would not survive name resolution.
    pub(super) fn compile_and_run(source: &str) -> Result<Val, String> {
        let mut compiler = Compiler::new();
        let mut program = parser::parse_hot(source).map_err(|e| format!("Parse error: {}", e))?;

        compiler
            .compile_program_unchecked(&mut program)
            .map_err(|e| format!("Compile error: {:?}", e))?;

        let program_arc = compiler.get_program_arc();
        let mut vm = VirtualMachine::new(
            program_arc,
            None,
            compiler.get_function_mapping_arc(),
            compiler.get_core_functions_arc(),
            compiler.get_type_implementations_arc(),
            compiler.get_core_variables_arc(),
            None,
        );

        vm.execute().map_err(|e| format!("{:?}", e))
    }

    /// Fused HOF pipelines must produce identical results to the interpreter for
    /// every supported shape (Tier 1 numeric/boolean and Tier 2 property access,
    /// `Dec`, and strings).
    #[test]
    fn hof_fusion_parity_with_interpreter() {
        let programs = [
            // --- Tier 1: Int / Bool ---
            // sum-even-squares
            r#"::t ns
f fn (n: Int): Int {
    range(1, add(n, 1))
    |> filter((x) { is-zero(mod(x, 2)) })
    |> map((x) { mul(x, x) })
    |> reduce((acc, x) { add(acc, x) }, 0)
}
f(100)"#,
            // collection-benchmark (map -> filter -> map -> reduce)
            r#"::t ns
f fn (n: Int): Int {
    range(1, add(n, 1))
    |> map((x) { mul(x, 3) })
    |> filter((x) { gt(x, 100) })
    |> map((x) { add(x, 1) })
    |> reduce((acc, x) { add(acc, x) }, 0)
}
f(500)"#,
            // filter -> length (count of evens)
            r#"::t ns
f fn (n: Int): Int {
    range(2, add(n, 1))
    |> filter((x) { is-zero(mod(x, 2)) })
    |> length()
}
f(1000)"#,
            // --- Tier 2: Dec (division promotes Int -> Dec, mixed reduce) ---
            r#"::t ns
f fn (n: Int): Dec {
    range(1, add(n, 1))
    |> map((x) { div(x, 2) })
    |> reduce((acc, x) { add(acc, x) }, 0)
}
f(50)"#,
            // --- Tier 2: property access / record projection ---
            r#"::t ns
make fn (n: Int): Vec<Map> {
    range(1, add(n, 1)) |> map((i) { {count: i} })
}
f fn (n: Int): Int {
    make(n)
    |> filter((x) { gt(x.count, 5) })
    |> map((x) { x.count })
    |> reduce((acc, x) { add(acc, x) }, 0)
}
f(20)"#,
            // --- Tier 2: strings (concat + template interpolation) ---
            r#"::t ns
f fn (n: Int): Str {
    range(1, add(n, 1))
    |> map((i) { `item-${i}` })
    |> reduce((acc, s) { concat(acc, concat(s, ",")) }, "")
}
f(10)"#,
            // Null interpolation should match `Str(null)` in fused templates.
            r#"::t ns
f fn (): Str {
    [null, "ok"] |> reduce((acc, item) { concat(acc, `item=${item};`) }, "")
}
f()"#,
            // --- Single-stage terminal reduce (matches string-concat-benchmark) ---
            r#"::t ns
f fn (n: Int): Str {
    reduce(range(n), (acc, i) { concat(acc, `item-${i}-`) }, "")
}
length(f(200))"#,
            // --- Results that change kind between Int and Dec, per element ---
            r#"::t ns
f fn (n: Int): Dec {
    range(1, add(n, 1))
    |> map((x) { div(x, 2) })
    |> map((d) { mul(d, 3) })
    |> reduce((acc, x) { add(acc, x) }, 0)
}
f(50)"#,
            // --- A Str accumulator replaced for every element, newest first ---
            r#"::t ns
f fn (n: Int): Str {
    range(1, add(n, 1))
    |> map((i) { `item-${i}` })
    |> map((s) { concat(s, "!") })
    |> reduce((acc, s) { concat(s, acc) }, "")
}
f(10)"#,
            // --- Some/All terminals ---
            r#"::t ns
f fn (n: Int): Bool {
    range(1, add(n, 1))
    |> filter((x) { gt(x, 10) })
    |> some((x) { eq(x, 42) })
}
f(100)"#,
            r#"::t ns
f fn (n: Int): Bool {
    range(1, add(n, 1))
    |> map((x) { mul(x, 2) })
    |> all((x) { is-zero(mod(x, 2)) })
}
f(100)"#,
            // --- Named-function stage callables ---
            r#"::t ns
is-even fn (x: Int): Bool {
    is-zero(mod(x, 2))
}
square fn (x: Int): Int {
    mul(x, x)
}
sum fn (acc: Int, x: Int): Int {
    add(acc, x)
}
f fn (n: Int): Int {
    range(1, add(n, 1))
    |> filter(is-even)
    |> map(square)
    |> reduce(sum, 0)
}
f(100)"#,
        ];
        for src in programs {
            let on = compile_and_run_with_std_conf(
                src,
                Some(crate::val!({"jit": {"hof": {"fusion": true}}})),
            )
            .expect("fusion-on run");
            let off = compile_and_run_with_std_conf(
                src,
                Some(crate::val!({"jit": {"hof": {"fusion": false}}})),
            )
            .expect("fusion-off run");
            assert_eq!(on, off, "fusion parity mismatch for:\n{}", src);
            let compiled =
                compile_and_run_with_std_conf(src, Some(crate::val!({"jit": {"threshold": 1}})))
                    .expect("compiled run");
            assert_eq!(on, compiled, "compiled code differs for:\n{}", src);
            // sanity: never null/error
            assert!(
                !matches!(on, Val::Null) && !on.is_err(),
                "unexpected result {:?} for:\n{}",
                on,
                src
            );
        }
    }

    /// Reading a few characters from the start of a string costs the same at
    /// any length. A read that copied the string would take far longer on the
    /// large one, so the margin leaves only that able to fail this.
    #[test]
    fn reading_the_start_of_a_string_costs_the_same_at_any_length() {
        let src = r#"::t ns
fastest-ms fn (f: Fn): Int {
    tries map(range(3), (_try) {
        start ::hot::time/epoch-millis(::hot::time/now())
        done map(range(500), (i) { f(i) })
        sub(::hot::time/epoch-millis(::hot::time/now()), start)
    })
    reduce(tries, min(%1, %2), first(tries))
}
timings fn (s: Str): Map {
    {
        slice-start: fastest-ms((i) { slice(s, 0, 5) }),
        get: fastest-ms((i) { get(s, 3) }),
        nth: fastest-ms((i) { ::hot::coll/nth(s, 3) }),
        index: fastest-ms((i) { s[3] }),
    }
}
sixteen-mb reduce(range(20), (acc, _i) { concat(acc, acc) }, "0123456789abcdef")
{small: timings("0123456789"), large: timings(sixteen-mb)}"#;
        for conf in [
            Some(val!({"jit": {"mode": "off"}})),
            Some(val!({"jit": {"threshold": 1}})),
        ] {
            let label = format!("{conf:?}");
            let out = compile_and_run_with_std_conf(src, conf).expect("run");
            let (Some(Val::Map(small)), Some(Val::Map(large))) = (out.get("small"), out.get("large"))
            else {
                panic!("{label}: unexpected result {out:?}");
            };
            for (read, small_ms) in small.iter() {
                let (Val::Int(small_ms), Some(Val::Int(large_ms))) = (small_ms, large.get(read)) else {
                    panic!("{label}: {read} has no timing");
                };
                assert!(
                    *large_ms <= small_ms * 20 + 100,
                    "{label}: {read} took {small_ms}ms on 10 characters, {large_ms}ms on 16 MB"
                );
            }
        }
    }

    /// Reading a Map or Vec shares its storage rather than copying it, which
    /// is what makes a read cost the same at any size. Each entry of the result
    /// holds the same collection, reached by a different read: a copy on any of
    /// those paths gives that entry an allocation of its own. The JIT reads
    /// values through different code, so both modes run.
    #[test]
    fn reads_share_collection_storage() {
        let src = r#"::t ns
same fn (x) { x }
annotated fn (x: Map): Map { x }
annotated-bytes fn (x: Bytes): Bytes { x }
bound fn (x) {
    y x
    z y
    z
}
held fn (x) {
    box {x: x}
    box.x
}
reads fn (m: Map, v: Vec, b: Bytes) {
    reader () { m }
    bytes-reader () { b }
    called map([1, 2], (i) { same(m) })
    mapped map([1], (i) { v })
    bytes-mapped map([1], (i) { same(b) })
    listed [m, v, b]
    {
        m: [same(m), annotated(m), bound(m), reader(), called[0], called[1], listed[0], held(m)],
        v: [same(v), bound(v), mapped[0], listed[1], held(v)],
        child: [m.child, get(m, "child"), same(m).child],
        item: [v[0], first(v), get(v, 0), same(v)[0]],
        b: [same(b), annotated-bytes(b), bound(b), bytes-reader(), bytes-mapped[0], listed[2], held(b)],
        data: [m.data, get(m, "data"), same(m).data],
    }
}
run fn () {
    b Bytes([1, 2, 3])
    m {child: {a: 1}, other: 2, data: Bytes([4, 5])}
    v [{b: 1}, {b: 2}]
    {m, v, b, reads: reads(m, v, b)}
}
run()
run()
run()"#;
        for conf in [
            Some(val!({"jit": {"mode": "off"}})),
            Some(val!({"jit": {"threshold": 1}})),
        ] {
            let label = format!("{conf:?}");
            let out = compile_and_run_with_std_conf(src, conf).expect("run");
            let field = |value: &Val, name: &str| value.get(name).expect(name);
            let reads = field(&out, "reads");
            let m = field(&out, "m");
            let v = field(&out, "v");
            let b = field(&out, "b");
            let child = field(&m, "child");
            let data = field(&m, "data");
            let Val::Vec(items) = &v else {
                panic!("v is {v:?}");
            };
            for (expected, name) in [
                (&m, "m"),
                (&v, "v"),
                (&child, "child"),
                (&items[0], "item"),
                (&b, "b"),
                (&data, "data"),
            ] {
                let Val::Vec(held) = field(&reads, name) else {
                    panic!("{name} is not a Vec");
                };
                for (index, value) in held.iter().enumerate() {
                    let shared = match (expected, value) {
                        (Val::Map(a), Val::Map(b)) => Arc::ptr_eq(a, b),
                        (Val::Vec(a), Val::Vec(b)) => Arc::ptr_eq(a, b),
                        (Val::Bytes(a), Val::Bytes(b)) => Arc::ptr_eq(a, b),
                        _ => false,
                    };
                    assert!(shared, "{label}: read {index} of {name} was copied: {value:?}");
                }
            }
        }
    }

    /// The other half of sharing: writing one holder of a collection leaves
    /// every other holder as it was, in both JIT modes. `shared-values.hot`
    /// covers the language's writes one by one.
    #[test]
    fn writes_leave_the_other_holders_of_a_collection() {
        let src = r#"::t ns
write fn (m: Map): Map {
    m.child.a 2
    m
}
m {child: {a: 1}}
held [m]
written write(m)
grown assoc(m, "b", 1)
[m.child.a, held[0].child.a, written.child.a, length(m), length(grown)]"#;
        assert_same_with_and_without_jit(src, &val!([1, 1, 2, 1, 2]));
    }

    /// `rest`, `butlast` and `slice` of a long Vec read its storage: writing
    /// what they return, or the Vec, leaves every other holder as it was.
    #[test]
    fn a_part_of_a_vec_keeps_its_items_apart() {
        let src = r#"::t ns
write fn (q: Vec): Vec {
    q[0] "w"
    q[] "end"
    q
}
drain fn (q: Vec, seen: Vec): Vec {
    if(is-empty(q), seen, drain(rest(q), [...seen, first(q)]))
}
unwind fn (q: Vec, seen: Vec): Vec {
    if(is-empty(q), seen, unwind(butlast(q), [...seen, last(q)]))
}
v range(200)
r rest(v)
b butlast(v)
s slice(v, 50, 180)
w write(r)
stack [...b, "top"]
[
    first(v), length(v), first(r), length(r), last(b), length(b),
    first(s), last(s), length(s), first(w), last(w), length(w),
    last(stack), length(stack), last(v),
    eq(drain(v, []), v), eq(unwind(v, []), reverse(v)), eq(rest(b), butlast(r))
]"#;
        assert_same_with_and_without_jit(
            src,
            &val!([
                0, 200, 1, 199, 198, 199, 50, 179, 130, "w", "end", 200, "top", 200, 199, true,
                true, true
            ]),
        );
    }

    /// A queue takes from the front and appends at the back, a stack does both
    /// at the end. Neither copies what it holds at each step.
    #[test]
    fn a_queue_and_a_stack_are_written_in_place() {
        let steps = [
            ("concat", "concat(rest(q), [first(q)])"),
            ("spread", "[...rest(q), first(q)]"),
            ("stack", "concat(butlast(q), [last(q)])"),
        ];
        const RUN_TO_RUN: usize = 200_000;
        for conf in [
            Some(val!({"jit": {"mode": "off"}})),
            None,
            Some(val!({"jit": {"threshold": 1}})),
        ] {
            for (name, step) in steps {
                let program = |n: usize| {
                    format!(
                        "::t ns\nrun fn (q: Vec, i: Int): Vec {{ if(eq(i, 0), q, run({step}, sub(i, 1))) }}\nlength(run(range({n}), {n}))"
                    )
                };
                let small = writes_under(&program(2000), conf.clone());
                let large = writes_under(&program(6000), conf.clone());
                assert!(
                    large.1 <= small.1 + RUN_TO_RUN,
                    "{name} under {conf:?}: the items copied grew with the queue, from {small:?} to {large:?}"
                );
            }
        }
    }

    /// The collection writes `src` makes in the interpreter: how many were
    /// in place, and how many items the others copied. Loading hot-std
    /// makes some of its own, the same for every program, so compare two
    /// programs rather than read one count.
    fn interpreted_writes(src: &str) -> (usize, usize) {
        writes_under(src, Some(val!({"jit": {"mode": "off"}})))
    }

    /// [`interpreted_writes`] under any configuration.
    fn writes_under(src: &str, conf: Option<Val>) -> (usize, usize) {
        let before = crate::val::write_stats::counts();
        compile_and_run_with_std_conf(src, conf).expect("run");
        let after = crate::val::write_stats::counts();
        (after.0 - before.0, after.1 - before.1)
    }

    /// With the JIT on, compiled code hands a collection it holds alone to
    /// the writer it calls on its last read, as the interpreter does, so the
    /// writer writes it in place. Building 6,000 items must then copy no
    /// more than building 2,000 does.
    #[test]
    fn a_large_collection_is_written_in_place_with_the_jit_on() {
        let builders = [
            (
                "assoc",
                "run fn (n: Int): Map { reduce(range(n), (acc, x) { assoc(acc, x, x) }, {}) }",
            ),
            (
                "vec spread",
                "run fn (n: Int): Vec { reduce(range(n), (acc, x) { [...acc, x] }, []) }",
            ),
            (
                "concat",
                "run fn (n: Int): Vec { reduce(range(n), (acc, x) { concat(acc, [x]) }, []) }",
            ),
            (
                "update",
                r#"run fn (n: Int): Map {
    reduce(range(n), (acc, x) { update(assoc(acc, x, x), "count", (c) { add(if(is-null(c), 0, c), 1) }) }, {})
}"#,
            ),
            (
                "update of a field that grows",
                r#"run fn (n: Int): Vec {
    reduce(range(n), (acc, x) { update(acc, "items", concat(%, [x])) }, {items: [], n: 0}).items
}"#,
            ),
            (
                "update of a record's field by a named function",
                r#"Log type { items: Vec, n: Int }
grow fn (xs: Vec): Vec { [...xs, 1] }
run fn (n: Int): Vec {
    reduce(range(n), (acc, x) { update(acc, "items", grow) }, Log({items: [], n: 0})).items
}"#,
            ),
            (
                "a typed tail call carrying the map",
                r#"step fn (i: Int, n: Int, acc: Map): Map {
    if(gte(i, n), acc, step(add(i, 1), n, assoc(acc, i, i)))
}
run fn (n: Int): Map { step(0, n, {}) }"#,
            ),
            (
                "a named reducer",
                r#"push fn (xs: Vec, x: Int): Vec { [...xs, x] }
run fn (n: Int): Vec { reduce(range(n), push, []) }"#,
            ),
            (
                "merge",
                "run fn (n: Int): Map { reduce(range(n), (acc, x) { merge(acc, assoc({}, x, x)) }, {}) }",
            ),
            (
                "a spread in one branch of a conditional",
                r#"run fn (n: Int): Vec {
    reduce(range(n), (acc, x) { if(gte(x, 0), [...acc, x], acc) }, [])
}"#,
            ),
            (
                "a key written when it is first seen",
                r#"run fn (n: Int): Map {
    reduce(range(n), (acc, x) { if(is-null(get(acc, x)), assoc(acc, x, 1), acc) }, {})
}"#,
            ),
            (
                "a tail call carrying what a conditional made",
                r#"step fn (i: Int, n: Int, acc: Vec): Vec {
    if(gte(i, n), acc, step(add(i, 1), n, if(gte(i, 0), [...acc, i], acc)))
}
run fn (n: Int): Vec { step(0, n, []) }"#,
            ),
            (
                "a collection of records in a record built anew for each",
                r#"Item type { x: Int }
State type { n: Int, items: Vec<Item> }
run fn (n: Int): Vec {
    reduce(range(n), (s, x) { State({n: x, items: [...s.items, Item({x: x})]}) }, State({n: 0, items: []})).items
}"#,
            ),
        ];
        // Both builds copy while their collection is small, and about as
        // much as each other. How much of that compiled code does varies a
        // little from run to run, because the tests of this process share
        // the hot-std functions they compile. A copy at every write of the
        // 4,000 further items would be some sixteen million.
        const RUN_TO_RUN: usize = 200_000;
        for conf in [None, Some(val!({"jit": {"threshold": 1}}))] {
            for (name, body) in builders {
                let label = format!("{name} under {conf:?}");
                let program = |n: usize| format!("::t ns\n{body}\nlength(run({n}))");
                let small = writes_under(&program(2000), conf.clone());
                let large = writes_under(&program(6000), conf.clone());
                assert!(
                    large.1 <= small.1 + RUN_TO_RUN,
                    "{label}: the items copied grew with the collection, from {small:?} to {large:?}"
                );
                assert!(
                    large.0 >= small.0 + 3900,
                    "{label}: writes in place did not grow with the collection, from {small:?} to {large:?}"
                );
            }
        }
    }

    /// Compiled code gives a value up where the interpreter does, on the
    /// last read by any instruction: one that writes, one that takes a part
    /// or wraps the value, a call it runs inline (`length`, `eq`, `is-null`),
    /// a call that spreads its arguments, a call of itself. A register that
    /// went on holding the value would have the next write to it copy it.
    #[test]
    fn compiled_code_holds_no_value_past_its_last_read() {
        let map = "reduce(range(300), (m, i) { assoc(m, i, i) }, {items: []})";
        let builders = [
            ("a spread into a new map", "{...acc, k: x}", map),
            ("a spread with several keys", "{...acc, k: x, l: x, m: x}", map),
            ("a chain of spreads", "b {...acc, k: x}\n c {...b, l: x}\n c", map),
            ("a spread of two maps", "{...acc, ...{k: x}}", map),
            ("a spread in a branch", "if(eq(x, null), acc, {...acc, k: x})", map),
            ("a spread that reads its map", "{...acc, k: length(acc)}", map),
            ("two appends to a part", "acc.items[] x\n acc.items[] x\n acc", "{items: []}"),
            ("a part read before it is written", "n length(acc.items)\n acc.items[] n\n acc", "{items: []}"),
            ("a part taken out and put back", "v acc.items\n acc.items null\n v[] x\n acc.items v\n acc", "{items: []}"),
            ("a length read first", "n length(acc)\n acc[] n\n acc", "[]"),
            ("a length in the write", "concat(acc, [length(acc)])", "[]"),
            ("a comparison first", "if(eq(acc, []), [x], concat(acc, [x]))", "[]"),
            ("a null check first", "if(is-null(acc), [x], concat(acc, [x]))", "null"),
            ("a match on it first", "match acc {\n Vec => { acc[] x\n acc }\n _ => { acc }\n }", "[]"),
            ("an item read first", "v acc[0]\n acc[0] add(v, 1)\n acc", "range(300)"),
            ("a call that spreads", "args [acc, x, x]\n assoc(...args)", "{}"),
            ("a record made of it", "b Bag({n: x, items: acc.items})\n b.items[] x\n b.items[] x\n b", "Bag({n: 1, items: []})"),
        ];
        // One copy of a collection of 2,000 or 6,000 items at every step
        // would be millions.
        const RUN_TO_RUN: usize = 200_000;
        for conf in [None, Some(val!({"jit": {"threshold": 1}}))] {
            for (name, body, initial) in builders {
                let label = format!("{name} under {conf:?}");
                let program = |n: usize| {
                    format!(
                        "::t ns\nBag type {{ n: Int, items: Vec }}\nstep fn (acc: Any, x: Any): Any {{\n {body}\n}}\nis-null(reduce(range({n}), step, {initial}))"
                    )
                };
                let small = writes_under(&program(2000), conf.clone());
                let large = writes_under(&program(6000), conf.clone());
                assert!(
                    large.1 <= small.1 + RUN_TO_RUN,
                    "{label}: the items copied grew with the steps, from {small:?} to {large:?}"
                );
            }
            // A function that calls itself passes on what it was given.
            let program = |n: usize| {
                format!(
                    r#"::t ns
add-up fn (i: Int, acc: Vec): Int {{ if(lte(i, 0), length(acc), add(1, add-up(sub(i, 1), [...acc, i]))) }}
fill fn (n: Int, acc: Vec): Vec {{ if(gte(length(acc), n), acc, fill(n, concat(acc, [1]))) }}
map(range(20), (i) {{ add-up({n}, []) }})
length(fill({}, []))"#,
                    10 * n
                )
            };
            let small = writes_under(&program(200), conf.clone());
            let large = writes_under(&program(600), conf.clone());
            assert!(
                large.1 <= small.1 + RUN_TO_RUN,
                "a self call under {conf:?}: the items copied grew with the calls, from {small:?} to {large:?}"
            );
        }
    }

    /// `{...m}` is the entries of `m`, so the map it makes holds the storage
    /// of `m` until either is written, in compiled code too.
    #[test]
    fn a_leading_map_spread_shares_the_storage_it_spreads() {
        let src = r#"::t ns
spread fn (m: Map): Map { {...m} }
run fn (): Vec {
    m {a: 1, b: 2}
    [m, spread(m)]
}
run()
run()
run()"#;
        for conf in [
            val!({"jit": {"mode": "off"}}),
            val!({"jit": {"threshold": 1}}),
        ] {
            let label = format!("{conf:?}");
            let out = compile_and_run_with_std_conf(src, Some(conf)).expect("run");
            let Val::Vec(maps) = &out else {
                panic!("{label}: {out:?}");
            };
            let (Val::Map(held), Val::Map(spread)) = (&maps[0], &maps[1]) else {
                panic!("{label}: {out:?}");
            };
            assert!(Arc::ptr_eq(held, spread), "{label}: the entries were copied");
        }
    }

    /// Writing in place what compiled code alone holds leaves everything
    /// else that holds it as it was: the map a spread read, a literal the
    /// code holds as a constant, a value read again later, the arguments a
    /// call spread, the caller's own. Each function runs often enough that a
    /// constant written or released by a call shows in the next.
    #[test]
    fn a_compiled_write_in_place_leaves_the_other_holders() {
        let src = r#"::t ns
P type { a: Int, items: Vec }
grown fn (m: Map, x: Int): Vec { n {...m, a: x, z: x} [n, m] }
overlaid fn (m: Map, x: Int): Map { {a: 0, ...m, ...{z: x}, a: x} }
literal fn (x: Int): Map { {...{a: 1, b: 2}, c: x} }
empty fn (x: Int): Vec { m {...{}} n {...m, k: x} [m, n] }
twice fn (m: Map, x: Int): Vec { b {...m, k: x} c {...m, k: add(x, 1)} [b.k, c.k, length(m)] }
self-spread fn (m: Map): Map { {...m, ...m, m: m} }
fields fn (p: P, x: Int): Vec { q P({...p, a: x}) q.items[] x [p.a, length(p.items), q.a, length(q.items)] }
parts fn (m: Map, x: Int): Vec { v m.items m.items[] x m.items[] x v[] 7 [length(v), length(m.items)] }
args fn (m: Map, x: Int): Vec { a [m, "k", x] r assoc(...a) [length(r), length(a[0]), length(m)] }
checked fn (v: Vec, x: Int): Vec { n length(v) w v w[] n e eq(v, w) [n, length(v), length(w), e, is-null(v)] }
matched fn (m: Any, x: Int): Any { match m { Map => { n m n.k x [length(m), length(n)] } _ => { m } } }
down fn (i: Int, acc: Vec): Vec { if(lte(i, 0), [length(acc)], concat(down(sub(i, 1), [...acc, i]), [length(acc)])) }
collected fn (m: Map, x: Int): Map {
    r cond-all { gt(x, 0) => { m } lt(x, 1000) => { {...m, k: x} } }
    r
}
step fn (x: Int): Vec {
    m {a: 1, b: 2}
    p P({a: 1, items: [1]})
    [grown(m, x), overlaid(m, x), literal(x), empty(x), twice(m, x), self-spread(m), fields(p, x),
     parts({items: [1]}, x), args(m, x), checked([1, 2], x), matched(m, x), down(3, []),
     vals(collected(m, x)), m, p.items]
}
rs map(range(1, 151), (x) { step(x) })
[length(rs), rs[149], eq(rs[7], step(8))]"#;
        let m = val!({"a": 1, "b": 2});
        let expected = val!([
            150,
            [
                [{"a": 150, "b": 2, "z": 150}, m.clone()],
                {"a": 150, "b": 2, "z": 150},
                {"a": 1, "b": 2, "c": 150},
                [{}, {"k": 150}],
                [150, 151, 2],
                {"a": 1, "b": 2, "m": m.clone()},
                [1, 1, 150, 2],
                [2, 3],
                [3, 2, 2],
                [2, 2, 3, false, false],
                [2, 3],
                [3, 2, 1, 0],
                [m.clone(), {"a": 1, "b": 2, "k": 150}],
                m,
                [1]
            ],
            true
        ]);
        assert_same_with_and_without_jit(src, &expected);
    }

    /// A spread that halts leaves compiled code through an exit that
    /// releases what the code still holds: not the map being built, which the
    /// merge took, and each other value once.
    #[test]
    fn a_compiled_spread_that_halts_releases_what_it_holds_once() {
        let src = r#"::t ns
bad fn (m: Map, x: Any): Map { b {...m, k: 1} c {j: b, ...b, ...x, l: 2} c }
over fn (x: Any): Map { {...x, l: 2} }
call-bad fn (m: Map, x: Any): Any { a [m, "k"] assoc(...a, ...x) }
m {a: [1, 2], b: 2}
rs map(range(150), (i) {
    [
        is-err(::hot::internal::exec/contain(bad, [m, i])),
        is-err(::hot::internal::exec/contain(over, [i])),
        is-err(::hot::internal::exec/contain(call-bad, [m, i])),
        length(bad(m, {z: i})),
        length(call-bad(m, [i])),
    ]
})
[length(rs), rs[0], rs[149], m]"#;
        let row = val!([true, true, true, 6, 3]);
        assert_same_with_and_without_jit(
            src,
            &val!([150, row.clone(), row, {"a": [1, 2], "b": 2}]),
        );
    }

    /// A deep assignment loads a variable, writes to it and stores it again,
    /// so a collection built by one is written in place too, and so is the
    /// part of a record or a Map that `m.items[] x` grows.
    #[test]
    fn a_collection_built_by_assignment_is_written_in_place() {
        let builders = [
            ("an append", "acc[] x\n acc", "[]"),
            ("a key", "acc[x] x\n acc", "{}"),
            ("a named key", "acc.last x\n acc[x] x\n acc", "{}"),
            ("two appends", "acc[] x\n acc[] x\n acc", "[]"),
            ("an append to a part", "acc.items[] x\n acc", "{n: 1, items: []}"),
            ("a key of a part", "acc.items[x] x\n acc", "{n: 1, items: {}}"),
            ("a part found by a variable", "k \"items\"\n acc[k][] x\n acc", "{n: 1, items: []}"),
            ("a part of a record", "acc.items[] x\n acc", "Bag({n: 1, items: []})"),
            ("another name for it", "v acc\n v[] x\n v", "[]"),
        ];
        const RUN_TO_RUN: usize = 200_000;
        let forms = builders.into_iter().flat_map(|(name, body, initial)| {
            [
                (name, format!("(acc, x) {{\n {body}\n }}"), body, initial),
                (name, "step".to_string(), body, initial),
            ]
        });
        for (name, step, body, initial) in forms {
            let program = |n: usize| {
                format!(
                    "::t ns\nBag type {{ n: Int, items: Vec }}\nstep fn (acc: Any, x: Any): Any {{\n {body}\n}}\nrun fn (n: Int): Any {{\n reduce(range(n), {step}, {initial})\n}}\nis-null(run({n}))"
                )
            };
            let small = interpreted_writes(&program(2000));
            let large = interpreted_writes(&program(6000));
            assert!(
                large.1 <= small.1 + RUN_TO_RUN,
                "{name}: the items copied grew with the collection, from {small:?} to {large:?}"
            );
            assert!(
                large.0 >= small.0 + 3900,
                "{name}: writes in place did not grow, from {small:?} to {large:?}"
            );
        }
    }

    /// Taking a value out of its variable for a write leaves everything else
    /// that holds it, or that reads the variable, as it was.
    #[test]
    fn a_write_by_assignment_leaves_the_other_holders() {
        let src = r#"::t ns
Bag type { n: Int, items: Vec }
branch fn (m: Map, on: Bool): Vec {
    cond {
        on => {
            m.items[] 9
            length(m.items)
        }
    }
    [length(m.items), m.n]
}
closure fn (m: Map): Vec {
    seen () { length(m.items) }
    m.items[] 9
    [seen(), length(m.items)]
}
held fn (m: Map): Vec {
    part m.items
    m.items[] 9
    m.items[] length(m.items)
    [length(part), length(m.items), last(m.items)]
}
failed fn (b: Bag): Vec {
    kept b
    b.items 5
    [is-err(b), length(kept.items)]
}
m {n: 1, items: [1]}
[branch(m, true), branch(m, false), closure(m), held(m), failed(Bag(m)), length(m.items)]"#;
        assert_same_with_and_without_jit(
            src,
            &val!([[1, 1], [1, 1], [1, 2], [1, 3, 2], [true, 1], 1]),
        );
    }

    /// A long string is appended to in place on the same terms, however the
    /// append is written, so that building 6,000 pieces copies no more than
    /// building 2,000 does.
    #[test]
    fn a_long_string_is_appended_to_in_place() {
        let builders = [
            (
                "template",
                "run fn (n: Int): Str { reduce(range(n), (acc, x) { `${acc}${x},` }, \"\") }",
            ),
            (
                "concat",
                "run fn (n: Int): Str { reduce(range(n), (acc, x) { concat(acc, `${x},`) }, \"\") }",
            ),
            (
                "concat of three",
                "run fn (n: Int): Str { reduce(range(n), (acc, x) { concat(acc, x, \",\") }, \"\") }",
            ),
            (
                "a typed reducer",
                "run fn (n: Int): Str { reduce(range(n), (acc: Str, x: Int) { `${acc}${x},` }, \"\") }",
            ),
            (
                "a named reducer",
                r#"push fn (text: Str, x: Int): Str { `${text}${x},` }
run fn (n: Int): Str { reduce(range(n), push, "") }"#,
            ),
            (
                "an append in one branch of a conditional",
                r#"run fn (n: Int): Str {
    reduce(range(n), (acc, x) { if(is-empty(acc), `${x}`, `${acc},${x}`) }, "")
}"#,
            ),
            (
                "a typed tail call carrying the text",
                r#"step fn (i: Int, n: Int, acc: Str): Str {
    if(gte(i, n), acc, step(add(i, 1), n, `${acc}${i},`))
}
run fn (n: Int): Str { step(0, n, "") }"#,
            ),
        ];
        // Compiled code may still copy the text a few times before it takes
        // over, a little differently from run to run. A copy for each of the
        // 4,000 further pieces would be some eighty million bytes.
        const RUN_TO_RUN: usize = 200_000;
        for conf in [
            Some(val!({"jit": {"mode": "off"}})),
            None,
            Some(val!({"jit": {"threshold": 1}})),
        ] {
            for (name, body) in builders {
                let label = format!("{name} under {conf:?}");
                let program = |n: usize| format!("::t ns\n{body}\nlength(run({n}))");
                let small = writes_under(&program(2000), conf.clone());
                let large = writes_under(&program(6000), conf.clone());
                assert!(
                    large.1 <= small.1 + RUN_TO_RUN,
                    "{label}: the bytes copied grew with the text, from {small:?} to {large:?}"
                );
                // A reduce that only appends doesn't call an append when the
                // JIT compiles it: it has a buffer of its own.
                let calls_the_append = conf
                    .as_ref()
                    .is_some_and(|conf| *conf == val!({"jit": {"mode": "off"}}))
                    || name.starts_with("a typed tail call");
                assert!(
                    !calls_the_append || large.0 >= small.0 + 3900,
                    "{label}: appends in place did not grow with the text, from {small:?} to {large:?}"
                );
            }
        }
    }

    /// An append leaves everything else that holds the text, or reads it
    /// afterwards, as it was.
    #[test]
    fn an_append_leaves_the_other_holders_of_a_string() {
        let src = r#"::t ns
grow fn (s: Str): Str { `${s}!` }
both fn (s: Str): Vec {
    a `${s}a`
    b concat(s, "b")
    c concat(s, "c", "d")
    [a, b, c, s]
}
base reduce(range(2000), (acc, x) { `${acc}${x},` }, "")
held {text: base}
grown grow(base)
twice `${base}${base}`
forks both(base)
[
    length(base),
    eq(base, held.text),
    eq(base, forks[3]),
    eq(base, join(map(range(2000), (x) { `${x},` }), "")),
    eq(grown, join([base, "!"], "")),
    eq(twice, join([base, base], "")),
    eq(forks[0], join([base, "a"], "")),
    eq(forks[1], join([base, "b"], "")),
    eq(forks[2], join([base, "cd"], "")),
]"#;
        assert_same_with_and_without_jit(
            src,
            &val!([8890, true, true, true, true, true, true, true, true]),
        );
    }

    /// Counting into a Map writes keys it already holds, so the Map stops
    /// growing while every call still writes it. Compiled code must write
    /// it in place all the same, whether the reducer reads the count first
    /// in the same call or binds it before the write.
    #[test]
    fn a_map_counted_into_is_written_in_place_with_the_jit_on() {
        let counters = [
            (
                "a count read inside the assoc",
                "run fn (ws: Vec): Map { reduce(ws, (acc, w) { assoc(acc, w, add(get(acc, w, 0), 1)) }, {}) }",
            ),
            (
                "a count bound before the assoc",
                r#"run fn (ws: Vec): Map {
    reduce(ws, (acc, w) {
        c add(get(acc, w, 0), 1)
        assoc(acc, w, c)
    }, {})
}"#,
            ),
            (
                "update",
                r#"run fn (ws: Vec): Map {
    reduce(ws, (acc, w) { update(acc, w, (c) { add(if(is-null(c), 0, c), 1) }) }, {})
}"#,
            ),
        ];
        // 300 distinct keys: a copy at every write of the 4,000 further
        // words would copy some 1.2 million items.
        const RUN_TO_RUN: usize = 200_000;
        for conf in [None, Some(val!({"jit": {"threshold": 1}}))] {
            for (name, body) in counters {
                let label = format!("{name} under {conf:?}");
                let program = |n: usize| {
                    format!(
                        "::t ns\n{body}\nlength(run(map(range({n}), (i) {{ mod(i, 300) }})))"
                    )
                };
                let small = writes_under(&program(2000), conf.clone());
                let large = writes_under(&program(6000), conf.clone());
                assert!(
                    large.1 <= small.1 + RUN_TO_RUN,
                    "{label}: the items copied grew with the words counted, from {small:?} to {large:?}"
                );
            }
        }
    }

    /// The second reduce a program runs with the same reducer finds it
    /// compiled from its first call. It must write in place as the first
    /// reduce did.
    #[test]
    fn a_reducer_compiled_by_an_earlier_reduce_writes_in_place() {
        let body = "run fn (n: Int): Map { reduce(range(n), (acc, x) { assoc(acc, x, x) }, {}) }";
        const RUN_TO_RUN: usize = 200_000;
        for conf in [None, Some(val!({"jit": {"threshold": 1}}))] {
            let label = format!("under {conf:?}");
            let program =
                |n: usize| format!("::t ns\n{body}\nfirst length(run(3000))\nlength(run({n}))");
            let small = writes_under(&program(2000), conf.clone());
            let large = writes_under(&program(6000), conf.clone());
            assert!(
                large.1 <= small.1 + RUN_TO_RUN,
                "{label}: the second reduce copied more as it grew, from {small:?} to {large:?}"
            );
            assert!(
                large.0 >= small.0 + 3900,
                "{label}: the second reduce did not write in place, from {small:?} to {large:?}"
            );
        }
    }

    /// A range a pipeline consumes alone streams; one read again afterwards
    /// is built, and both give the same answers compiled or not.
    #[test]
    fn ranges_stream_into_reduce_only_when_nothing_else_reads_them() {
        let src = r#"::t ns
joined fn (n: Int): Str { reduce(range(n), (acc, i) { concat(acc, `${i},`) }, "") }
both fn (n: Int): Int {
    xs range(n)
    t reduce(xs, (a, i) { add(a, i) }, 0)
    add(t, length(xs))
}
rs map(range(120), (i) { [joined(5), both(10)] })
rs[119]"#;
        assert_same_with_and_without_jit(src, &val!(["0,1,2,3,4,", 55]));
    }

    /// An Int in a template is written as its digits, without a String of
    /// its own, and reads as `to_string` writes it, at both ends of the range.
    #[test]
    fn template_ints_read_as_their_digits() {
        for n in [0, 7, -7, 10, -10, 1234567890, i64::MAX, i64::MIN] {
            let mut digits = [0u8; 20];
            assert_eq!(
                crate::lang::runtime::vm::int_digits(n, &mut digits),
                n.to_string()
            );
        }
        let src = r#"::t ns
label fn (i: Int, s: Str): Str { `${s}:${i}|${sub(0, i)}|${null}|${true}|${1.50}` }
map(range(150), (i) { label(i, "n") })[149]"#;
        assert_same_with_and_without_jit(src, &val!("n:149|-149||true|1.50"));
    }

    /// A function held in a parameter is called by its value: a named
    /// function through the dispatch cache, a closure by its compiled code.
    /// An implicit arrow on the way in still applies, once.
    #[test]
    fn functions_called_through_parameters_run_right_compiled_or_not() {
        let src = r#"::t ns
Meters type { m: Int }
Meters -> Int fn (x: Meters): Int { x.m }
twice fn (f: Fn, x: Int): Int { f(f(x)) }
inc fn (x: Int): Int { add(x, 1) }
times fn (k: Int): Fn { (x) { mul(x, k) } }
total fn (n: Int): Int {
    reduce(range(n), (acc, i) { add(acc, twice(inc, i), twice(times(2), i)) }, 0)
}
[total(200), twice(inc, Meters({m: 5}))]"#;
        assert_same_with_and_without_jit(src, &val!([99900, 7]));
    }

    /// A map literal builds at its full size in one step (`MakeMap`), in the
    /// interpreter and in compiled code alike: keys in the literal's order,
    /// values computed in that order, nested literals built the same way.
    #[test]
    fn map_literals_keep_their_order_and_values_compiled_or_not() {
        let src = r#"::t ns
record fn (i: Int): Map {
    {z: i, a: add(i, 1), m: {inner: [i, mul(i, 2)], "quoted key": `n${i}`}, b: null}
}
rs map(range(150), (i) { record(i) })
last rs[149]
[length(rs), keys(last), last.a, last.m.inner, get(last.m, "quoted key"), to-json(rs[3])]"#;
        assert_same_with_and_without_jit(
            src,
            &val!([
                150,
                ["z", "a", "m", "b"],
                150,
                [149, 298],
                "n149",
                r#"{"z":3,"a":4,"m":{"inner":[3,6],"quoted key":"n3"},"b":null}"#
            ]),
        );
    }

    /// A loop keeps the compiled code its callback ran by for its later
    /// items. An item the code doesn't fit, here a Str among Ints, goes the
    /// long way, and the items after it are right again. Each loop keeps its
    /// own: a second call of `scaled` captures another `k`.
    #[test]
    fn a_loop_runs_its_callback_right_when_its_items_change_type() {
        let src = r#"::t ns
bump fn (xs: Vec): Vec { map(xs, (x) { if(is-str(x), length(x), add(x, 1)) }) }
scaled fn (xs: Vec, k: Int): Int { reduce(xs, (acc, x) { add(acc, mul(x, k)) }, 0) }
r bump(concat(range(200), ["ab", "cde"], range(3)))
[length(r), r[0], r[199], r[200], r[201], r[202], r[204],
 scaled(range(300), 1), scaled(range(300), 10)]"#;
        assert_same_with_and_without_jit(
            src,
            &val!([205, 1, 200, 2, 3, 1, 3, 44850, 448500]),
        );
    }

    /// A call gives its argument registers up, so a writer that receives
    /// the result of another call is that value's only holder and writes it
    /// in place. Only the first writer of a chain copies: it is handed a
    /// literal, which the program's constants hold too.
    #[test]
    fn a_writer_writes_in_place_what_a_call_handed_it() {
        let chain = |links: usize| {
            let mut expression = "[0]".to_string();
            for link in 1..=links {
                expression = format!("concat({expression}, [{link}])");
            }
            format!("::t ns\nrun fn (): Vec {{ {expression} }}\nlength(run())")
        };
        let short = interpreted_writes(&chain(2));
        let long = interpreted_writes(&chain(12));
        assert_eq!(long.1, short.1, "no more is copied for a longer chain");
        assert_eq!(long.0, short.0 + 10, "every further link writes in place");
        assert_eq!(
            compile_and_run_with_std_conf(&chain(12), None).expect("run"),
            Val::Int(13)
        );
    }

    /// With the JIT on, compiled code writes a collection it is given in
    /// place, as the interpreter does, at every size and however seldom it
    /// writes: builders through `reduce` and through a tail-call loop, writing
    /// on every call, on every other call, and on one call in sixteen. Every
    /// write is in place, and the items copied don't grow with the build.
    #[test]
    fn compiled_builders_write_in_place_at_every_size() {
        for every in [1, 2, 16] {
            let builders = [
                (
                    "reduce",
                    format!(
                        r#"run fn (n: Int): Vec {{
    reduce(range(n), (acc, x) {{ if(eq(mod(x, {every}), 0), [...acc, x], acc) }}, [])
}}"#
                    ),
                ),
                (
                    "a tail-call loop",
                    format!(
                        r#"step fn (i: Int, n: Int, acc: Vec): Vec {{
    if(gte(i, n), acc, step(add(i, 1), n, if(eq(mod(i, {every}), 0), [...acc, i], acc)))
}}
run fn (n: Int): Vec {{ step(0, n, []) }}"#
                    ),
                ),
            ];
            for (name, body) in &builders {
                let label = format!("{name} writing one call in {every}");
                let program = |n: usize| format!("::t ns\n{body}\nlength(run({n}))");
                let jit = || Some(val!({"jit": {"threshold": 1}}));
                let small = writes_under(&program(512 * every), jit());
                let large = writes_under(&program(4096 * every), jit());
                assert!(
                    large.0 >= small.0 + 3584 - 8,
                    "{label}: the further writes were not in place, from {small:?} to {large:?}"
                );
                assert!(
                    large.1 <= small.1 + 1000,
                    "{label}: the items copied grew with the build, from {small:?} to {large:?}"
                );
            }
        }
    }

    /// Compiled, binding the collection a function was given to another name
    /// hands it on, so the write after it is in place as well.
    #[test]
    fn a_compiled_binding_hands_its_value_on() {
        let builders = [
            (
                "a tail-call loop",
                r#"step fn (n: Int, acc: Vec): Vec {
    if(eq(n, 0), acc, serial {
        v acc
        step(sub(n, 1), [...v, n])
    })
}
run fn (n: Int): Vec { step(n, []) }"#,
            ),
            (
                "reduce into a map",
                r#"run fn (n: Int): Map {
    reduce(range(n), (acc, x) {
        m acc
        assoc(m, x, x)
    }, {})
}"#,
            ),
        ];
        for (name, body) in builders {
            let program = |n: usize| format!("::t ns\n{body}\nlength(run({n}))");
            let jit = || Some(val!({"jit": {"threshold": 1}}));
            let small = writes_under(&program(512), jit());
            let large = writes_under(&program(4096), jit());
            assert!(
                large.0 >= small.0 + 3584 - 8,
                "{name}: the further writes were not in place, from {small:?} to {large:?}"
            );
            assert!(
                large.1 <= small.1 + 1000,
                "{name}: the items copied grew with the build, from {small:?} to {large:?}"
            );
        }
    }

    /// Building a collection one element at a time writes it in place: the
    /// last read of a variable moves its value out, a call gives its
    /// arguments up, `reduce` gives its accumulator up, and a function
    /// returns by moving, so each writer is the only holder of what it
    /// writes. A copy per element is what made these builds quadratic: the
    /// items copied grew with the square of the size. So building eleven
    /// times as much must copy next to nothing more.
    #[test]
    fn building_a_collection_copies_it_a_fixed_number_of_times() {
        let builders = [
            (
                "vec spread",
                "run fn (n: Int): Vec { reduce(range(n), (acc, x) { [...acc, x] }, []) }",
            ),
            (
                "concat",
                "run fn (n: Int): Vec { reduce(range(n), (acc, x) { concat(acc, [x]) }, []) }",
            ),
            (
                "local rebound to its own update",
                r#"run fn (n: Int): Vec {
    reduce(range(n), (xs, x) {
        longer [...xs, x]
        longest [...longer, x]
        longest
    }, [])
}"#,
            ),
            (
                "assoc",
                "run fn (n: Int): Map { reduce(range(n), (acc, x) { assoc(acc, x, x) }, {}) }",
            ),
            (
                "assoc twice, after a read of the map",
                r#"run fn (n: Int): Map {
    reduce(range(n), (acc, x) { assoc(assoc(acc, "count", add(get(acc, "count", 0), 1)), x, x) }, {})
}"#,
            ),
            (
                "map spread",
                r#"run fn (n: Int): Map {
    reduce(range(n), (acc, x) { {...assoc(acc, x, x), newest: x} }, {})
}"#,
            ),
            (
                "merge",
                "run fn (n: Int): Map { reduce(range(n), (acc, x) { merge(acc, assoc({}, x, x)) }, {}) }",
            ),
            (
                "update",
                r#"run fn (n: Int): Map {
    reduce(range(n), (acc, x) { update(assoc(acc, x, x), "count", (c) { add(if(is-null(c), 0, c), 1) }) }, {})
}"#,
            ),
            (
                "a typed tail call carrying the map",
                r#"step fn (i: Int, n: Int, acc: Map): Map {
    if(gte(i, n), acc, step(add(i, 1), n, assoc(acc, i, i)))
}
run fn (n: Int): Map { step(0, n, {}) }"#,
            ),
            (
                "a function that takes the collection last",
                r#"put fn (k: Int, v: Int, m: Map): Map { assoc(m, k, v) }
run fn (n: Int): Map { reduce(range(n), (acc, x) { put(x, x, acc) }, {}) }"#,
            ),
            (
                "locals in a function",
                r#"step fn (xs: Vec, x: Int): Vec {
    longer [...xs, x]
    longest [...longer, x]
    longest
}
run fn (n: Int): Vec { reduce(range(n), step, []) }"#,
            ),
            (
                "a namespace function of a core function's name, called before it is defined",
                r#"run fn (n: Int): Vec { reduce(range(n), (acc, x) { interleave(acc, x) }, []) }
interleave fn (xs: Vec, x: Int): Vec { [...xs, x] }"#,
            ),
            (
                "a namespace function of a core function's name",
                r#"zipmap fn (xs: Vec, x: Int): Vec { [...xs, x] }
run fn (n: Int): Vec { reduce(range(n), (acc, x) { zipmap(acc, x) }, []) }"#,
            ),
            (
                "a named reducer",
                r#"push fn (xs: Vec, x: Int): Vec { [...xs, x] }
run fn (n: Int): Vec { reduce(range(n), push, []) }"#,
            ),
            (
                "a spread in one branch of a conditional",
                r#"run fn (n: Int): Vec {
    reduce(range(n), (acc, x) { if(gte(x, 0), [...acc, x], acc) }, [])
}"#,
            ),
            (
                "a key written when it is first seen",
                r#"run fn (n: Int): Map {
    reduce(range(n), (acc, x) { if(is-null(get(acc, x)), assoc(acc, x, 1), acc) }, {})
}"#,
            ),
            (
                "a tail call carrying what a conditional made",
                r#"step fn (i: Int, n: Int, acc: Vec): Vec {
    if(gte(i, n), acc, step(add(i, 1), n, if(gte(i, 0), [...acc, i], acc)))
}
run fn (n: Int): Vec { step(0, n, []) }"#,
            ),
        ];
        for (name, body) in builders {
            let program = |n: usize| format!("::t ns\n{body}\nlength(run({n}))");
            let small = interpreted_writes(&program(40));
            let large = interpreted_writes(&program(440));
            assert!(
                large.1 <= small.1 + 8,
                "{name}: the items copied grew with the collection, from {small:?} to {large:?}"
            );
            assert!(
                large.0 >= small.0 + 400,
                "{name}: writes in place did not grow with the collection, from {small:?} to {large:?}"
            );
        }
    }

    /// A read costs the same whatever the size of the collection. One that
    /// scaled would take far longer on the large collection, so the margin
    /// leaves only that able to fail this. `bench-large-reads.hot` prints the
    /// numbers.
    #[test]
    fn reads_cost_the_same_at_any_size() {
        let src = r#"::t ns
ignore-it fn (coll, i) { i }
fastest-ms fn (f: Fn): Int {
    tries map(range(3), (_try) {
        start ::hot::time/epoch-millis(::hot::time/now())
        done map(range(500), (i) { f(i) })
        sub(::hot::time/epoch-millis(::hot::time/now()), start)
    })
    reduce(tries, min(%1, %2), first(tries))
}
rows fn (n: Int): Vec {
    map(range(n), (i) { {k: `k-${i}`, v: "some text in the value"} })
}
timings fn (n: Int, b: Bytes): Map {
    v rows(n)
    m index-by(v, %.k)
    {
        map-pass: fastest-ms((i) { ignore-it(m, i) }),
        map-get: fastest-ms((i) { get(m, "k-0") }),
        map-dot: fastest-ms((i) { m.k-0 }),
        map-length: fastest-ms((i) { length(m) }),
        vec-pass: fastest-ms((i) { ignore-it(v, i) }),
        vec-index: fastest-ms((i) { v[0] }),
        vec-first: fastest-ms((i) { first(v) }),
        bytes-pass: fastest-ms((i) { ignore-it(b, i) }),
        bytes-length: fastest-ms((i) { length(b) }),
        bytes-get: fastest-ms((i) { get(b, 0) }),
    }
}
sixty-four-mb reduce(range(6), (acc, _i) { concat(acc, acc) }, random-bytes(1000000))
{small: timings(10, random-bytes(10)), large: timings(200000, sixty-four-mb)}"#;
        for conf in [
            Some(val!({"jit": {"mode": "off"}})),
            Some(val!({"jit": {"threshold": 1}})),
        ] {
            let label = format!("{conf:?}");
            let out = compile_and_run_with_std_conf(src, conf).expect("run");
            let (Some(Val::Map(small)), Some(Val::Map(large))) = (out.get("small"), out.get("large"))
            else {
                panic!("{label}: unexpected result {out:?}");
            };
            for (read, small_ms) in small.iter() {
                let (Val::Int(small_ms), Some(Val::Int(large_ms))) = (small_ms, large.get(read)) else {
                    panic!("{label}: {read} has no timing");
                };
                assert!(
                    *large_ms <= small_ms * 20 + 100,
                    "{label}: {read} took {small_ms}ms small, {large_ms}ms large"
                );
            }
        }
    }

    /// Meta keeps a call written in it unevaluated, and the call runs when the
    /// value read from meta is passed to a function. That needs a walk over the
    /// argument, which every other program is spared.
    #[test]
    fn a_call_in_meta_runs_when_its_value_is_passed() {
        let src = r#"::t ns
bump fn (n: Int): Int { add(n, 1) }
same fn (x) { x }
f meta {count: bump(1), list: [bump(2)], plain: 1} fn () { 1 }
g fn () {
    m ::hot::meta/get(f)
    out same(m)
    [out.count, out.list, out.plain, same(m.list)]
}
g()"#;
        let expected = val!([2, [3], 1, [3]]);
        let out = compile_and_run_with_std_ast(src).expect("run");
        assert_eq!(out, expected);
    }

    /// What `src` gives with `conf`, and how many fused runs compiled code made.
    fn run_counting_compiled_fused_runs(src: &str, conf: Option<Val>) -> (Val, u64) {
        let before = crate::lang::runtime::jit::fused_runs_for_test();
        let out = compile_and_run_with_std_conf(src, conf).expect("run");
        (out, crate::lang::runtime::jit::fused_runs_for_test() - before)
    }

    /// A function that crosses the JIT threshold keeps its pipeline fused.
    /// Compiled code that called each stage on its own ran this about 20x
    /// slower. A benchmark that stays under the threshold can't see that, so
    /// this runs past it, at the threshold's default.
    #[test]
    fn a_pipeline_stays_fused_once_its_function_is_compiled() {
        let src = r#"::t ns
f fn (n: Int): Int {
    range(1, add(n, 1))
    |> filter((x) { is-zero(mod(x, 2)) })
    |> map((x) { mul(x, x) })
    |> reduce((acc, x) { add(acc, x) }, 0)
}
run fn (): Int {
    reduce(range(150), (_acc, _i) { f(20) }, 0)
}
run()"#;
        let (out, runs) = run_counting_compiled_fused_runs(src, None);
        assert_eq!(out, val!(1540));
        assert!(runs >= 40, "compiled code made {runs} fused runs");

        // The kill switch reaches compiled code too.
        let (out, runs) =
            run_counting_compiled_fused_runs(src, Some(val!({"jit": {"hof": {"fusion": false}}})));
        assert_eq!(out, val!(1540));
        assert_eq!(runs, 0, "fusion is off");
    }

    /// Fusion runs its stages and their operations natively, so a namespace
    /// that reaches another function by one of their names runs them as
    /// written, in compiled code as in the interpreter.
    #[test]
    fn compiled_code_does_not_fuse_over_a_shadowed_name() {
        let src = r#"::t ns
add fn (a: Int, b: Int): Int { 7 }
f fn (v: Vec): Int {
    reduce(v, (acc, x) { add(acc, x) }, 0)
}
[f([1, 2]), f([1, 2]), f([1, 2])]"#;
        let (out, runs) = run_counting_compiled_fused_runs(src, Some(val!({"jit": {"threshold": 1}})));
        assert_eq!(out, val!([7, 7, 7]));
        assert_eq!(runs, 0);
    }

    /// Compiled code tries a fused run and keeps the stages for a de-opt, and
    /// both paths meet with the same registers. So each of these runs with the
    /// JIT off, where only the stages run, and compiled from the first call:
    /// work around the pipeline has to read what it left, and a de-opt has to
    /// reach the stages. Failures have to match as well.
    #[test]
    fn compiled_pipelines_give_what_the_stages_give() {
        let programs = [
            // Values made before the pipeline, read after it.
            r#"::t ns
f fn (v: Vec, label: Str): Map {
    before {label: label, size: length(v)}
    total v
    |> filter((x) { gt(x, 1) })
    |> map((x) { mul(x, 2) })
    |> reduce((acc, x) { add(acc, x) }, 0)
    again v |> map((x) { add(x, 1) }) |> reduce((acc, x) { add(acc, x) }, 100)
    {before, total, again, label, v}
}
[f([1, 2, 3], "a"), f([1, 2, 3], "a"), f([4, 5], "b")]"#,
            // A count held raw, then used.
            r#"::t ns
f fn (v: Vec): Int {
    count v |> filter((x) { gt(x, 1) }) |> length()
    add(mul(count, 10), 1)
}
[f([1, 2, 3]), f([]), f([5])]"#,
            // A pipeline in each arm of a flow.
            r#"::t ns
f fn cond (n: Int): Int {
    gt(n, 5) => { range(n) |> map((x) { mul(x, 2) }) |> reduce((acc, x) { add(acc, x) }, 0) }
    eq(n, 5) => { range(n) |> filter((x) { gt(x, 1) }) |> length() }
    => { add(n, 1) }
}
[f(9), f(5), f(1), f(9), f(5)]"#,
            // Bools from `some` and `all`, branched on.
            r#"::t ns
f fn (v: Vec): Str {
    if(v |> map((x) { mul(x, 2) }) |> some((x) { gt(x, 4) }), "some", "none")
}
g fn (v: Vec): Str {
    if(v |> all((x) { gt(x, 0) }), "all", "not all")
}
[f([1, 2, 3]), f([1]), g([1, 2]), g([0, 1]), f([]), g([])]"#,
            // A pipeline among the arguments of a self tail call.
            r#"::t ns
f fn cond (i: Int, acc: Int): Int {
    eq(i, 0) => { acc }
    => {
        f(
            sub(i, 1),
            add(acc, range(i) |> map((x) { mul(x, 2) }) |> reduce((a, x) { add(a, x) }, 0)),
        )
    }
}
[f(5, 0), f(50, 1)]"#,
            // A pipeline with another call's register live around it.
            r#"::t ns
f fn (n: Int, s: Str): Str {
    `${s}:${add(mul(n, 2), range(n) |> reduce((a, x) { add(a, x) }, 0))}:${s}`
}
[f(3, "x"), f(4, "y"), f(5, "z")]"#,
            // A pipeline in a lambda that gets hot.
            r#"::t ns
f fn (ns: Vec): Vec {
    map(ns, (n) { range(n) |> map((x) { mul(x, 2) }) |> reduce((a, x) { add(a, x) }, 0) })
}
f([1, 2, 3, 4, 5, 6, 7, 8, 9, 10])"#,
            // Results of other types, where a register holds them owned.
            r#"::t ns
f fn (n: Int): Vec {
    dec range(1, n) |> map((x) { div(x, 2) }) |> reduce((a, x) { add(a, x) }, 0)
    text reduce(range(n), (a, i) { concat(a, `i${i}`) }, "")
    [dec, text, dec]
}
[f(4), f(6), f(4)]"#,
            // De-opts: a predicate that isn't a Bool, and a source of another type.
            r#"::t ns
f fn (v: Vec): Int {
    v |> filter((x) { x }) |> reduce((a, x) { add(a, x) }, 0)
}
g fn (m: Any): Any {
    reduce(m, (a, x) { add(a, x) }, 0)
}
[f([1, 2]), f([]), f([3]), g([1, 2]), g({a: 1, b: 2}), g([3])]"#,
            // Overflow de-opts, and the stages report it.
            r#"::t ns
f fn (v: Vec): Int {
    reduce(v, (a, x) { mul(a, x) }, 1)
}
[f([2, 3]), f([9223372036854775807, 2]), f([4])]"#,
            // A range the fused run declines.
            r#"::t ns
f fn (n: Any): Int {
    range(n) |> reduce((a, x) { add(a, x) }, 0)
}
[f(3), f(1.5), f(3)]"#,
        ];
        // Where a failure is reported from differs between the tiers.
        let comparable = |result: Result<Val, String>| {
            result.map_err(|err| {
                err.split("instruction_pointer").next().unwrap().to_string()
            })
        };
        for src in programs {
            let stages = compile_and_run_with_std_conf(src, Some(val!({"jit": {"mode": "off"}})));
            let before = crate::lang::runtime::jit::fused_runs_for_test();
            let compiled =
                compile_and_run_with_std_conf(src, Some(val!({"jit": {"threshold": 1}})));
            let runs = crate::lang::runtime::jit::fused_runs_for_test() - before;
            assert!(runs > 0, "compiled code made no fused run of:\n{src}");
            assert_eq!(
                comparable(stages),
                comparable(compiled),
                "compiled code differs for:\n{src}"
            );
        }
    }

    /// Runs `src` compiled, with `edit` given the instructions of `::t/f` and
    /// its one pipeline. Returns the result and how many fused runs it made.
    fn run_with_pipeline_edited(
        src: &str,
        edit: impl FnOnce(&mut Vec<Instruction>, &PipelinePlan),
    ) -> (Val, u64) {
        let before = crate::lang::runtime::jit::fused_runs_for_test();
        let out = run_with_std_edited(
            src,
            Some(val!({"jit": {"threshold": 1}})),
            false,
            false,
            |program| {
                let id = program
                    .functions
                    .iter()
                    .position(|function| function.name == "::t/f")
                    .expect("the function exists");
                let plans = detect_compilable_pipelines(
                    &program.functions[id].instructions,
                    program,
                    Some(&program.functions[id]),
                );
                let [plan] = plans.as_slice() else {
                    panic!("expected one pipeline, found {plans:?}");
                };
                edit(&mut program.functions[id].instructions, plan);
            },
        )
        .expect("run");
        (out, crate::lang::runtime::jit::fused_runs_for_test() - before)
    }

    const READS_ITS_ARGUMENT_THROUGH_A_PIPELINE: &str = r#"::t ns
f fn (v: Vec): Int {
    v |> filter((x) { gt(x, 1) }) |> reduce((a, x) { add(a, x) }, 0)
}
run fn (): Map {
    v [1, 2, 3]
    total reduce(range(300), (acc, _i) { add(acc, f(v)) }, 0)
    {v, total}
}
run()"#;

    fn assert_read_argument_released(out: &Val, runs: u64) {
        assert!(runs >= 200, "compiled code made {runs} fused runs");
        assert_eq!(out.get("total"), Some(val!(1500)));
        let Some(Val::Vec(v)) = out.get("v") else {
            panic!("unexpected result {out:?}");
        };
        assert!(
            Arc::strong_count(&v) < 10,
            "{} references to the collection remain",
            Arc::strong_count(&v)
        );
    }

    // The compiler writes fresh registers in a pipeline's stages, so these
    // rewrite the bytecode for the cases it doesn't reach today. A fused run
    // skips those stages, and what follows treats the registers as they left
    // them, so it has to leave the same ownership.

    /// The register the source was loaded into, before the stages: the first
    /// instruction after the parameter checks loads it.
    fn loaded_source_register(instructions: &[Instruction]) -> u32 {
        let first = instructions
            .iter()
            .find(|ins| !matches!(ins, Instruction::CheckParam { .. }));
        let Some(Instruction::LoadVar { dest, .. }) = first else {
            panic!("expected the source to load first, found {instructions:?}");
        };
        *dest
    }

    /// A stage overwrites a register that owned a value: its value is released.
    #[test]
    fn a_fused_run_releases_what_its_stages_overwrite() {
        let (out, runs) = run_with_pipeline_edited(
            READS_ITS_ARGUMENT_THROUGH_A_PIPELINE,
            |instructions, plan| {
                let source = loaded_source_register(instructions);
                // The `reduce` initial value, the last argument it loads, goes
                // through the source's register.
                let Instruction::Call { args_start, .. } = instructions[plan.last_stage_ip] else {
                    panic!("expected the last stage's call");
                };
                let span = plan.first_stage_ip..plan.last_stage_ip;
                let initial_move = span
                    .clone()
                    .rev()
                    .find(|&ip| {
                        matches!(instructions[ip], Instruction::Move { dest, .. } if dest == args_start + 2)
                    })
                    .expect("the initial value moves into place");
                let Instruction::Move { src, .. } = &mut instructions[initial_move] else {
                    unreachable!();
                };
                let loaded = std::mem::replace(src, source);
                for ins in &mut instructions[span] {
                    if let Instruction::LoadConst { dest, .. } = ins
                        && *dest == loaded
                    {
                        *dest = source;
                    }
                }
            },
        );
        assert_read_argument_released(&out, runs);
    }

    /// The result lands in a register that owned a value: its value is
    /// released, and the result takes its place.
    #[test]
    fn a_fused_run_releases_what_its_result_replaces() {
        let (out, runs) = run_with_pipeline_edited(
            READS_ITS_ARGUMENT_THROUGH_A_PIPELINE,
            |instructions, plan| {
                // The first stage's argument register owns its source.
                let source = plan.source_reg;
                let Instruction::Call { dest, .. } = &mut instructions[plan.last_stage_ip] else {
                    panic!("expected the last stage's call");
                };
                let result = std::mem::replace(dest, source);
                for ins in &mut instructions[plan.last_stage_ip + 1..] {
                    if let Instruction::Return { value } = ins
                        && *value == result
                    {
                        *value = source;
                    }
                }
            },
        );
        assert_read_argument_released(&out, runs);
    }

    /// A stage leaves a value owned in a register that held a raw scalar. What
    /// follows releases that register, so a fused run mustn't leave the scalar
    /// there: released as a value, it is a wild pointer.
    #[test]
    fn a_fused_run_leaves_no_scalar_where_its_stages_leave_a_value() {
        let src = r#"::t ns
f fn (n: Int, v: Vec): Int {
    k add(n, 7)
    total v |> filter((x) { gt(x, 1) }) |> reduce((a, x) { add(a, x) }, 0)
    add(total, k)
}
run fn (): Int {
    v [1, 2, 3]
    reduce(range(300), (acc, _i) { add(acc, f(1, v)) }, 0)
}
run()"#;
        let (out, runs) = run_with_pipeline_edited(src, |instructions, plan| {
            // The first stage's result moves to the register that held the 7,
            // a constant Int, which is held raw.
            let scalar = instructions[..plan.first_stage_ip]
                .iter()
                .find_map(|ins| match ins {
                    Instruction::LoadConst { dest, .. } => Some(*dest),
                    _ => None,
                })
                .expect("the 7 loads before the pipeline");
            let Instruction::Call { dest, .. } = &mut instructions[plan.first_stage_ip] else {
                panic!("expected the first stage's call");
            };
            let result = std::mem::replace(dest, scalar);
            for ins in &mut instructions[plan.first_stage_ip + 1..=plan.last_stage_ip] {
                if let Instruction::Move { src, .. } = ins
                    && *src == result
                {
                    *src = scalar;
                }
            }
        });
        assert!(runs >= 200, "compiled code made {runs} fused runs");
        assert_eq!(out, val!(3900));
    }

    /// Compiled code owns references to the values it reads. A fused run
    /// leaves its registers holding what the stages would own, so it has to
    /// release the same references, on the fused path and on a de-opt's.
    #[test]
    fn compiled_pipelines_release_what_they_read() {
        let src = r#"::t ns
fused fn (v: Vec): Int {
    v |> filter((x) { gt(x, 1) }) |> map((x) { mul(x, 2) }) |> reduce((a, x) { add(a, x) }, 0)
}
deopts fn (v: Vec): Int {
    v |> filter((x) { x }) |> reduce((a, x) { add(a, x) }, 0)
}
run fn (): Map {
    v [1, 2, 3]
    total reduce(range(300), (acc, _i) { add(acc, add(fused(v), deopts(v))) }, 0)
    {v, total}
}
run()"#;
        let (out, runs) = run_counting_compiled_fused_runs(src, Some(val!({"jit": {"threshold": 1}})));
        assert!(runs >= 200, "compiled code made {runs} fused runs");
        assert_eq!(out.get("total"), Some(val!(4800)));
        let Some(Val::Vec(v)) = out.get("v") else {
            panic!("unexpected result {out:?}");
        };
        assert!(
            Arc::strong_count(&v) < 10,
            "{} references to the collection remain",
            Arc::strong_count(&v)
        );
    }

    /// Helper to compile and execute Hot code with hot-std included
    pub(super) fn compile_and_run_with_std(source: &str) -> Result<Val, String> {
        compile_and_run_with_std_conf(source, None)
    }

    /// End-to-end smoke for the `string-concat` benchmark shape with fusion on:
    /// the result must match the interpreter exactly. The deterministic guard
    /// that the pipeline actually fuses (rather than de-opting on every call)
    /// lives in `jit_hof::tests::detect_reads_source_from_live_arg_register`,
    /// which does not depend on process-global telemetry counters.
    #[test]
    fn string_concat_benchmark_shape_correct() {
        let src = r#"::t ns
f fn (n: Int): Str {
    reduce(range(n), (acc, i) { concat(acc, `item-${i}-`) }, "")
}
length(f(200))"#;
        let out = compile_and_run_with_std_conf(
            src,
            Some(crate::val!({"jit": {"hof": {"fusion": true}}})),
        )
        .expect("run");
        assert_eq!(out, Val::Int(1690), "unexpected concat length");
    }

    #[test]
    fn jit_function_ref_constructor_dispatches_by_name() {
        let src = r#"::t ns
make-error fn (n: Int): Any { err(`jit-constructor-${n}`) }
make-error(1)
make-error(2)
make-error(3)"#;
        let out = compile_and_run_with_std_conf(
            src,
            Some(crate::val!({"jit": {"threshold": 1}})),
        )
        .expect("JIT FunctionRef constructor call");
        assert!(out.is_err(), "expected Result.Err, got {out:?}");
        assert!(
            out.unwrap_err()
                .is_some_and(|value| value.to_string().contains("jit-constructor-3")),
            "unexpected Result.Err payload: {out:?}"
        );
    }

    /// Run `src` interpreted and with the JIT compiling after one call; both
    /// must produce `expected`.
    fn assert_same_with_and_without_jit(src: &str, expected: &Val) {
        for conf in [None, Some(crate::val!({"jit": {"threshold": 1}}))] {
            let label = if conf.is_some() { "jit" } else { "interpreter" };
            let out = compile_and_run_with_std_conf(src, conf)
                .unwrap_or_else(|e| panic!("{label} run failed: {e}\n{src}"));
            assert_eq!(&out, expected, "{label} result for:\n{src}");
        }
    }

    /// A deep-path set that fails a typed value's update leaves the
    /// assigned name that error, as a failed update at depth one does,
    /// whatever holds the typed value; the function goes on.
    #[test]
    fn a_failed_deep_path_update_is_the_assignments_result() {
        let source = r#"::t ns
Pos type Int where gt(%, 0)
In type { n: Pos }
M type { i: In }
id fn (x: Any): Any { x }
f fn (): Vec {
    m M({i: In({n: 1})})
    m.i.n id(-1)
    p {i: In({n: 1})}
    p.i.n id(-1)
    q {a: {i: In({n: 1})}}
    q.a.i.n id(-1)
    v [In({n: 1})]
    v[0].n id(-1)
    ok {a: {i: In({n: 1})}}
    ok.a.i.n 5
    [is-err(m), is-err(p), is-err(q), is-err(v), ok.a.i.n, "went on"]
}
f()
f()"#;
        assert_same_with_and_without_jit(source, &val!([true, true, true, true, 5, "went on"]));
    }

    /// A failed update stored by an ordinary write is a value like any
    /// other: the map, record or vector written keeps its other fields.
    /// Only a deep path's write-back of the part it updated makes the
    /// holder the error.
    #[test]
    fn a_stored_failed_update_is_an_ordinary_value() {
        let source = r#"::t ns
Pos type Int where gt(%, 0)
Rec type { n: Pos }
In type { n: Pos, last: Any? }
M type { i: In }
id fn (x: Any): Any { x }
f fn (): Vec {
    e assoc(Rec({n: 1}), "n", id(-1))
    state {count: 1}
    state.last-err e
    s2 {count: 2, inner: {x: 1}}
    s2.inner.last-err e
    s3 {count: 3}
    k "last-err"
    s3[k] e
    v [{a: 1}]
    v[0].err e
    m M({i: In({n: 1})})
    m.i.n id(-1)
    d {a: {i: In({n: 1})}}
    k2 "a"
    d[k2].i.n id(-1)
    [is-err(e), state.count, is-err(state.last-err), s2.count, s2.inner.x,
     is-err(s2.inner.last-err), s3.count, is-err(s3.last-err), v[0].a, is-err(v[0].err),
     is-err(m), is-err(d)]
}
f()
f()"#;
        assert_same_in_every_mode(
            source,
            &val!([true, 1, true, 2, 1, true, 3, true, 1, true, true, true]),
        );
    }

    /// A plain JSON map carrying a `"$type"` key that is no Hot tag (an
    /// unqualified name, or a variant's name without the wrapper shape) is
    /// no typed value: an update of it checks nothing. Updates read tags by
    /// the rule dispatch uses (`val::hot_tag`), so a native record such as
    /// a parsed `Uri` keeps its field checks.
    #[test]
    fn an_update_of_a_plain_map_with_a_type_key_checks_no_type() {
        let source = r#"::t ns
User type { age: Int where gt(%, 18) }
f fn (): Vec {
    j from-json(`{"$type": "User", "age": 10}`)
    a assoc(j, "age", 5)
    m merge(j, {age: 3})
    v from-json(`{"$type": "::t/User.Admin", "age": 10}`)
    b assoc(v, "age", 5)
    u ::hot::uri/parse("https://a.b/c")
    [is-err(a), a.age, is-err(m), m.age, is-err(b), b.age,
     is-err(assoc(User({age: 20}), "age", 5)), is-err(assoc(u, "port", "x"))]
}
f()
f()"#;
        assert_same_in_every_mode(
            source,
            &val!([false, 5, false, 3, false, 5, true, true]),
        );
    }

    /// A refined newtype's constructor gives a plain value, so a map tagged
    /// with its name was made some other way, and `is-type` checks it.
    #[test]
    fn is_type_checks_a_tagged_value_of_a_refined_newtype() {
        let source = r#"::t ns
Pos type Int where gt(%, 0)
f fn (): Vec {
    bad from-json(`{"$type": "::t/Pos", "$val": -5}`)
    [is-type(bad, Pos), is-type(Pos(5), Pos), is-type(5, Pos), is-type(-5, Pos)]
}
f()
f()"#;
        assert_same_in_every_mode(source, &val!([false, true, true, false]));
    }

    /// An open enum takes a plain Map as one of its values; its `where`
    /// holds for that Map too.
    #[test]
    fn an_open_enum_checks_its_where_on_a_plain_map() {
        let source = r#"::t ns
Shape enum open { Sq(Int), Pt } where (s) { not(eq(s, {bad: true})) }
takes fn (c: Shape): Str { "ok" }
id fn (x: Any): Any { x }
f fn (): Vec {
    [takes(id({bad: false})), is-err(takes(id({bad: true}))), takes(id(Shape.Pt))]
}
f()
f()"#;
        assert_same_in_every_mode(source, &val!(["ok", true, "ok"]));
    }

    /// A merge into a plain Map checks a typed value it deep-merges into in
    /// a program with no `where` or literal types at all, as `check_merge`
    /// does.
    #[test]
    fn a_merge_checks_typed_values_without_constraint_types() {
        let source = r#"::t ns
Inner type { n: Int }
call-lib(::hot::coll/merge, [{inner: Inner({n: 1})}, {inner: {n: "bad"}}])"#;
        let out = compile_and_run(source).expect("run");
        assert!(out.is_err(), "expected the merge's ConstraintError, got {out:?}");
    }

    /// Types named across namespaces resolve in the namespace that wrote
    /// them: a chain of types over a built-in one (`D` over `::aa/Dist`
    /// over `Meters`), and a type another namespace re-exports.
    #[test]
    fn types_named_across_namespaces_keep_their_checks() {
        let source = r#"::aa ns
Meters type Int
Dist type Meters
Pos type Int where gt(%, 0)

::re ns
Pos ::aa/Pos

::bb ns
D type ::aa/Dist
id fn (x: Any): Any { x }
takes fn (p: ::re/Pos): Int { 1 }
all fn (): Vec {
    [is-err(D(id("x"))), is-type(D(id(5)), D), is-err(takes(id(-1))), takes(id(2))]
}
all()
all()"#;
        assert_same_with_and_without_jit(source, &val!([true, true, true, 1]));
    }

    #[test]
    fn pr409_r4_flat_native_records_pass_generic_map_checks() {
        let source = r#"::t ns
Hold type { m: Map<Str, Any> }
Ints type { m: Map<Str, Int> }
takes-map fn (m: Map<Str, Any>): Bool { is-map(m) }
id fn (x: Any): Any { x }
all fn (): Vec {
    t ::hot::time/now()
    u ::hot::uri/parse("https://a.b:80/c")
    [is-err(takes-map(id(t))), is-err(takes-map(id(u))),
     is-err(Hold({m: id(t)})), is-err(Hold({m: id(u)})),
     is-type(Hold({m: id(t)}).m, ::hot::time/Instant),
     is-type(Hold({m: id(u)}).m, ::hot::uri/Uri),
     is-err(Ints({m: id(t)})), is-err(Ints({m: id(u)}))]
}
all()
all()"#;
        assert_same_in_every_mode(
            source,
            &val!([false, false, false, false, true, true, false, true]),
        );
    }

    #[test]
    fn pr409_r4_postwalk_checks_flat_native_records() {
        let source = r#"::t ns
all fn (): Vec {
    u ::hot::uri/parse("https://a.b:80/c")
    bad-top postwalk((x) { if(eq(x, 80), "bad", x) }, u)
    bad-nested postwalk((x) { if(eq(x, 80), "bad", x) }, {u: u})
    [is-err(bad-top), is-err(bad-nested)]
}
all()
all()"#;
        assert_same_in_every_mode(source, &val!([true, true]));
    }

    #[test]
    fn pr409_r4_postwalk_checks_directly_nested_tagged_wrappers() {
        let source = r#"::t ns
Inner type { x: Int where gt(%, 0), y: Int } where gt(%.x, %.y)
Wrap type Any
E enum { A(Inner | Str) }
all fn (): Vec {
    bad-field from-json(`{"$type": "::t/Inner", "$val": {"x": -5, "y": 1}}`)
    bad-where from-json(`{"$type": "::t/Inner", "$val": {"x": 5, "y": 10}}`)
    conv-inner from-json(`{"$type": "::t/Inner", "$val": {"x": 5.0, "y": 1}}`)
    bad-wrap-field postwalk((v) { Wrap(bad-field) }, 0)
    bad-wrap-where postwalk((v) { Wrap(bad-where) }, 0)
    bad-enum-field postwalk((v) { from-json(`{"$type": "::t/E.A", "$val": {"$type": "::t/Inner", "$val": {"x": -5, "y": 1}}}`) }, 0)
    bad-enum-where postwalk((v) { from-json(`{"$type": "::t/E.A", "$val": {"$type": "::t/Inner", "$val": {"x": 5, "y": 10}}}`) }, 0)
    conv-wrap postwalk((v) { Wrap(conv-inner) }, 0)
    [is-err(bad-wrap-field), is-err(bad-wrap-where),
     is-err(bad-enum-field), is-err(bad-enum-where),
     conv-wrap]
}
all()
all()"#;
        assert_same_in_every_mode(
            source,
            &val!([
                true,
                true,
                true,
                true,
                {"$type": "::t/Wrap", "$val": {"$type": "::t/Inner", "$val": {"x": 5, "y": 1}}}
            ]),
        );
    }

    #[test]
    fn pr409_r4_enum_variant_fn_payload_is_checked() {
        let source = r#"::t ns
MyFn type Fn
Action enum { Callback(Fn) }
id fn (x: Any): Any { x }
all fn (): Vec {
    [is-err(Action.Callback(id(42))),
     is-err(Action.Callback(id("nope"))),
     is-err(Action.Callback((x) { x })),
     is-err(Action.Callback(id(::t/id))),
     is-err(Action.Callback(MyFn((x) { x })))]
}
all()
all()"#;
        assert_same_in_every_mode(source, &val!([true, true, false, false, false]));
    }

    #[test]
    fn pr409_r4_hof_does_not_fuse_fixed_overload_shadowed_by_variadic() {
        // f1 has a fusible fixed 1-arg body (mul(x, 100)), then a variadic
        // 1-param overload (...xs: Int) returning 99. At runtime, the VM
        // dispatches 1-arg calls to the last-declared overload (variadic -> 99).
        // map |> reduce triggers jit_hof fusion; it must agree with the VM.
        let source = r#"::t ns
f1 fn
  (x: Int): Int { mul(x, 100) },
  (...xs: Int): Int { 99 }
run fn (items: Vec<Int>): Int {
    items |> map(f1) |> reduce((acc, y) { add(acc, y) }, 0)
}
all fn (): Vec {
    [f1(1), run([1, 2])]
}
all()
all()
all()"#;
        assert_same_in_every_mode(source, &val!([99, 198]));
    }

    #[test]
    fn pr409_r4_composed_alias_with_any_key_matches_str_key_behavior() {
        // Map<Any, Pos> should be treated as a composed plain alias just like
        // Map<Str, Pos>: its TypeMeta is Alias (not nominal Newtype), so a
        // forged tagged map from JSON with an invalid value fails is-type.
        let source = r#"::t ns
Pos type Int where gt(%, 0)
MS type Map<Str, Pos>
MA type Map<Any, Pos>
all fn (): Vec {
    bad-ms from-json(`{"$type": "::t/MS", "$val": {"a": -1}}`)
    bad-ma from-json(`{"$type": "::t/MA", "$val": {"a": -1}}`)
    [is-type(bad-ms, MS), is-type(bad-ma, MA),
     is-type({a: 1}, MA), is-type({a: -1}, MA)]
}
all()
all()"#;
        assert_same_in_every_mode(source, &val!([false, false, true, false]));
    }

    #[test]
    fn pr409_r5_null_captures_stay_null_across_direct_locals_lambdas_and_jit() {
        let source = r#"::t ns
x 999
rebind-after-null fn (): Any {
    y null
    a fn (): Any { y }
    y 77
    [a(), a]
}
shadow-top-and-core fn (x: Any, count: Any): Vec {
    f fn (n: Int): Vec { [x, count, n] }
    l () { [x, count] }
    [f, l]
}
all fn (): Vec {
    r rebind-after-null()
    a2 r[1]
    s shadow-top-and-core(null, null)
    f s[0]
    l s[1]
    [r[0], a2(), f(1), l()]
}
all()
all()
all()"#;
        assert_same_in_every_mode(
            source,
            &val!([null, null, [null, null, 1], [null, null]]),
        );
    }

    #[test]
    fn pr409_r5_local_custom_constructors_capture_enclosing_variables() {
        let source = r#"::t ns
outer fn (offset: Int): Vec {
    Shifted type { x: Int }
    Shifted type fn (n: Int): Shifted { Shifted({x: add(n, offset)}) }
    Newt type Int
    Newt type fn (n: Int, extra: Int): Newt { Newt(add(add(n, extra), offset)) }
    s Shifted(5)
    [s.x, is-type(s, Shifted), Newt(2, 3), (n: Int) { Shifted(n).x }, Shifted]
}
all fn (): Vec {
    r outer(10)
    mk r[3]
    ctor r[4]
    [r[0], r[1], eq(Int(r[2]), 15), mk(7), ctor(8).x]
}
all()
all()"#;
        assert_same_in_every_mode(source, &val!([15, true, true, 17, 18]));
    }

    #[test]
    fn pr409_r6_parallel_declarations_and_variables_outlive_the_block() {
        // A function, type or variable a `parallel` block binds is in scope
        // after it, and a variable it binds shadows an earlier local function
        // of that name. A declaration in one of its branches ends with the
        // branch.
        let source = r#"::t ns
decl-after fn (n: Int): Vec {
    r parallel {
        sq fn (x: Int): Int { mul(x, x) }
        a sq(2)
    }
    t parallel {
        P type { x: Int }
        b P({x: 1})
    }
    c parallel {
        h fn (x: Int): Int { add(x, n) }
        a h(1)
    }
    g fn (x: Int): Int { h(x) }
    [r.a, sq(4), t.b.x, P({x: 2}).x, c.a, c.h(2), g(3)]
}
var-shadows fn (n: Int): Vec {
    h fn () { 1 }
    x fn () { "fn" }
    before h()
    r parallel {
        h 5
        k add(h, 1)
        x add(n, 1)
    }
    [before, r.k, h, add(h, 1), is-fn(x), x, is-err(h())]
}
branch-local fn (n: Int): Vec {
    p1: All<Map> parallel {
        sq fn (x: Int): Int { mul(x, x) }
        a sq(4)
    }
    p2 parallel {
        b {
            sq fn (x: Int): Int { add(x, 1) }
            sq(4)
        }
        c sq(5)
        {
            q fn (x: Int): Int { add(x, n) }
            q(1)
        }
    }
    [p1.a, p2.b, p2.c, sq(6)]
}
all fn (): Vec {
    [decl-after(100), var-shadows(1), branch-local(1)]
}
all()
all()"#;
        assert_same_in_every_mode(
            source,
            &val!([
                [4, 16, 1, 2, 101, 102, 103],
                [1, 6, 5, 6, false, 2, true],
                [16, 5, 25, 36]
            ]),
        );
    }

    #[test]
    fn pr409_r6_local_type_default_constructor_joins_its_custom_ones() {
        // A value whose type is known only when the call runs reaches the
        // default constructor of a type declared in a body, as it does at
        // the top of a namespace (`top`).
        let source = r#"::t ns
rows fn (rs: Vec): Vec {
    Row type { id: Int, name: Str }
    Row type fn (id: Int): Row { Row({id: id, name: "anon"}) }
    concat(map(rs, (r) { Row(r).name }), [Row(7).name])
}
fields-last fn (rs: Vec): Vec {
    Row type fn (id: Int): Row { Row({id: id, name: "anon"}) }
    Row type { id: Int, name: Str }
    seven add(3, 4)
    concat(map(rs, (r) { Row(r).name }), [Row(seven).name])
}
plain fn (n: Int): Vec {
    Meters type Int
    Meters type fn (s: Str): Meters { Meters(length(s)) }
    five add(2, 3)
    [Int(Meters("abc")), Int(Meters(5)), Int(Meters(five))]
}
capturing fn (n: Int): Vec {
    Meters type Int
    Meters type fn (s: Str): Meters { Meters(add(length(s), n)) }
    five add(2, 3)
    [Int(Meters("abc")), Int(Meters(5)), Int(Meters(five))]
}
TopM type Int
TopM type fn (s: Str): TopM { TopM(length(s)) }
top fn (): Vec {
    five add(2, 3)
    [Int(TopM("abc")), Int(TopM(5)), Int(TopM(five))]
}
all fn (): Vec {
    rs [{id: 1, name: "a"}, {id: 2, name: "b"}]
    [rows(rs), fields-last(rs), plain(100), capturing(100), top()]
}
all()
all()"#;
        assert_same_in_every_mode(
            source,
            &val!([
                ["a", "b", "anon"],
                ["a", "b", "anon"],
                [3, 5, 5],
                [103, 5, 5],
                [3, 5, 5]
            ]),
        );
    }

    #[test]
    fn pr409_r6_local_function_values_run_their_own_declaration() {
        // Two blocks at the top of a namespace declare `h`, and so do two
        // bodies whose names differ only by a count (`g@f`'s second `h` and
        // the first `h` of the second `g@f`): each value runs its own code.
        // `once` is the block function whose name nothing shares; `m1` and
        // `m2` share the name of one with several signatures.
        let source = r#"::t ns
r1 {
    k 5
    h fn (x: Vec): Int { add(length(x), k) }
    map([[1], [1, 2]], h)
}
r2 {
    k 7
    h fn (x: Vec): Int { add(length(x), mul(k, 100)) }
    map([[1], [1, 2]], h)
}
once {
    solo fn (x: Vec): Int { length(x) }
    map([[1], [1, 2]], solo)
}
m1 {
    k 1
    pick fn (x: Int): Int { add(x, k) }, (x: Str): Str { concat(x, "1") }
    map([1, "a"], pick)
}
m2 {
    k 100
    pick fn (x: Int): Int { add(x, k) }, (x: Str): Str { concat(x, "2") }
    map([1, "a"], pick)
}
nested fn (n: Int): Vec {
    a {
        g fn (x: Int) {
            p {
                h fn (y: Vec): Int { 1 }
                map([[x]], h)
            }
            q {
                h fn (y: Vec): Int { 2 }
                map([[x]], h)
            }
            [p, q]
        }
        g(n)
    }
    b {
        g fn (x: Int) {
            h fn (y: Vec): Int { 3 }
            map([[x]], h)
        }
        g(n)
    }
    [a, b]
}
all fn (): Vec {
    [r1, r2, once, [m1, m2], nested(1)]
}
all()
all()"#;
        assert_same_in_every_mode(
            source,
            &val!([
                [6, 7],
                [701, 702],
                [1, 2],
                [[2, "a1"], [101, "a2"]],
                [[[1], [2]], [3]]
            ]),
        );
    }

    #[test]
    fn pr409_r6_block_function_value_is_as_strict_as_a_function() {
        // The value of a function declared in a block at the top of a
        // namespace takes the arguments the function does, whether or not
        // another block declares the name: another count is refused, with
        // the function named as written.
        let blocks = |call: &str| {
            format!(
                r#"::t ns
r1 {{
    h fn (x: Int): Int {{ x }}
    two fn (a: Int): Int {{ a }}, (a: Int, b: Int): Int {{ add(a, b) }}
    g h
    t two
    [{call}, t(1), t(1, 2), map([5], g)]
}}
r2 {{
    h fn (x: Int): Int {{ add(x, 100) }}
    two fn (a: Int): Int {{ add(a, 100) }}, (a: Int, b: Int): Int {{ add(a, b, 100) }}
    g h
    t two
    [g(1), t(1), t(1, 2), map([5], g)]
}}
[r1, r2]"#
            )
        };
        assert_same_in_every_mode(
            &blocks("g(1)"),
            &val!([[1, 1, 3, [5]], [101, 101, 103, [105]]]),
        );
        assert_fails_in_every_mode(
            &blocks("g(1, 2)"),
            "Function 'h' expects 1 arguments, got 2",
        );
        assert_fails_in_every_mode(
            &blocks("t(1, 2, 3)"),
            "Function 'two' expects 1 or 2 arguments, got 3",
        );
        let alone = r#"::t ns
r {
    h fn (x: Int): Int { x }
    g h
    g(1, 2)
}
r"#;
        assert_fails_in_every_mode(alone, "Function 'h' expects 1 arguments, got 2");
    }

    #[test]
    fn pr409_r6_block_function_values_keep_their_code_across_repl_entries() {
        // Each entry of a session is compiled apart. A block of a later
        // entry that declares `h` again leaves the first block's function
        // value running its own code, and as strict as it was.
        let mut repl = crate::lang::repl::ReplSession::new_default();
        repl.eval("r1 { h fn (x: Vec): Int { 1 } h }").unwrap();
        assert_eq!(repl.eval("[r1([0]), h([0])]").unwrap(), val!([1, 1]));
        repl.eval("r2 { h fn (x: Vec): Int { 2 } h }").unwrap();
        assert_eq!(
            repl.eval("[r1([0]), r2([0]), h([0])]").unwrap(),
            val!([1, 2, 2])
        );
        let error = repl
            .eval("[r1([0], [0])]")
            .expect_err("one argument too many");
        assert!(
            error.contains("Function 'h' expects 1 arguments, got 2"),
            "{error}"
        );
    }

    #[test]
    fn pr409_r6_block_functions_recur_and_reach_later_ones() {
        // In a block at the top of a namespace a function calls itself, in
        // tail position or not, and one declared further down the block,
        // as the same declarations do in a function body.
        let first = r#"
    k 1
    v fn (a: Int, ...rest: Int): Int { add(a, length(rest), k) }
    cnt fn (n: Int, acc: Int): Int { if(lte(n, 0), acc, cnt(sub(n, 1), add(acc, k))) }
    fact fn (x: Int): Int { if(lte(x, 1), k, mul(x, fact(sub(x, 1)))) }
    go fn cond (x: Int, acc: Int): Int {
        eq(x, 0) => { add(acc, k) }
        => { go(sub(x, 1), add(acc, 1)) }
    }
    ev fn (x: Int): Bool { if(eq(x, 0), true, od(sub(x, 1))) }
    od fn (x: Int): Bool { if(eq(x, 0), false, ev(sub(x, 1))) }
    first fn (x: Int): Int { second(x) }
    second fn (x: Int): Int { add(x, k) }
    [map([10], v), apply([1, 2, 3], v), map([3], (n) { cnt(n, 0) }), fact(4), map([3], fact),
     go(5000, 0), ev(10), map([3, 4], od), first(1), map([1], first)]
"#;
        let second = r#"
    k 100
    v fn (a: Int, ...rest: Int): Int { add(a, length(rest), k) }
    cnt fn (n: Int, acc: Int): Int { if(lte(n, 0), acc, cnt(sub(n, 1), add(acc, k))) }
    fact fn (x: Int): Int { if(lte(x, 1), k, mul(x, fact(sub(x, 1)))) }
    [map([10], v), apply([1, 2, 3], v), map([3], (n) { cnt(n, 0) }), fact(4), map([3], fact)]
"#;
        let expected = val!([
            [[11], 4, [3], 24, [6], 5001, true, [true, false], 2, [2]],
            [[110], 103, [300], 2400, [600]]
        ]);
        let blocks = format!("::t ns\nr1 {{{first}}}\nr2 {{{second}}}\n[r1, r2]");
        assert_same_in_every_mode(&blocks, &expected);
        let bodies = format!(
            "::t ns\nf1 fn (): Vec {{{first}}}\nf2 fn (): Vec {{{second}}}\n[f1(), f2()]"
        );
        assert_same_in_every_mode(&bodies, &expected);
    }

    #[test]
    fn pr409_r6_block_predicates_read_the_names_of_their_namespace() {
        // A variable or function a block at the top of a namespace binds is
        // a name of the namespace, so a `where` predicate written in the
        // block reads it as one written at the top of the namespace does.
        let declarations = [
            "n 5",
            "big fn (x: Int): Bool { gt(x, 3) }",
            "over fn (x: Int): Bool { gt(x, n) }",
            "x: Int where gt(%, n) 10",
            "Pos type Int where gt(%, n)",
            "Big type Int where big(%)",
            "Over type Int where over(%)",
        ]
        .join("\n");
        let result = "[x, Pos(7), is-err(Pos(id(1))), Big(7), is-err(Big(id(1))), Over(7), is-err(Over(id(5))), n]";
        let head = "::t ns\nid fn (x: Any): Any { x }\n";
        let expected = val!([10, 7, true, 7, true, 7, true, 5]);
        assert_same_in_every_mode(
            &format!("{head}r {{\n{declarations}\n{result}\n}}\nr"),
            &expected,
        );
        assert_same_in_every_mode(
            &format!("{head}{declarations}\nr {result}\nr"),
            &expected,
        );
    }

    #[test]
    fn pr409_r6_preconditions_call_functions_their_parameters_are_named_as() {
        // A precondition reaches its parameters through `%`, so `in`,
        // `length`, `first` and `not` in it are the functions, whatever the
        // parameters are called: at the top of a namespace, in a body and
        // in a block.
        let signatures = "g fn (in: Vec, value: Int) where in(%.value, %.in): Int { value }
i fn (length: Int, xs: Vec) where eq(length(%.xs), %.length): Int { length }
j fn (first: Int, xs: Vec) where eq(first(%.xs), %.first): Int { first }
k fn (not: Bool, x: Int) where not(lt(%.x, 0)): Int { x }";
        let calls = "[g([1, 2], id(2)), is-err(g([1, 2], id(3))), i(id(2), [1, 2]), is-err(i(id(1), [1, 2])), j(id(1), [1, 2]), is-err(j(id(2), [1, 2])), k(true, id(1)), is-err(k(true, id(-1)))]";
        let head = "::t ns\nid fn (x: Any): Any { x }\n";
        let expected = val!([2, true, 2, true, 1, true, 1, true]);
        for source in [
            format!("{head}{signatures}\nr {calls}\nr"),
            format!("{head}f fn (v: Int): Any {{\n{signatures}\n{calls}\n}}\nf(1)"),
            format!("{head}r {{\n{signatures}\n{calls}\n}}\nr"),
        ] {
            assert_same_in_every_mode(&source, &expected);
        }
    }

    #[test]
    fn pr409_r6_messages_show_written_names_and_leave_text_alone() {
        // `user@host.com` in a template literal of a predicate's source
        // reads like the name of `user` declared in `host`, and stays as
        // written. A second `P` in the body is `P` in the message a field
        // of it fails with, whatever its type's literals hold.
        let source = r#"::t ns
host fn (x: Any, c: Any, z: Any): Any {
    user fn (s: Str where ne(%, `user@host.com`)): Str { s }
    Mail type Str where ne(%, `Mail@host.com`)
    P type { v: Int }
    P type { v: Int where gt(%, 0), w: "a@host.x" | "b" }
    [err-value(user(x)).message, err-value(Mail(c)).message, err-value(P({v: 1, w: c})).message, err-value(P({v: z, w: "b"})).message]
}
host("user@host.com", "Mail@host.com", 0)"#;
        assert_same_in_every_mode(
            source,
            &val!([
                "parameter `s` of `::t/user` failed `ne(%, `user@host.com`)`",
                "constructor of `Mail` failed `ne(%, `Mail@host.com`)`",
                "constructor of `P` at `w` expected \"a@host.x\" | \"b\", got Str",
                "constructor of `P` at `v` failed `gt(%, 0)`"
            ]),
        );
    }

    #[test]
    fn pr409_r6_predicates_run_the_constructor_their_call_names() {
        // Fields passed to a record go to its default constructor, which
        // reads nothing of the body, so a predicate may build one that way
        // while a constructor of the record's own reads a body variable.
        let source = "::t ns
f fn (q: Int): Any {
    k 5
    P type { x: Int }
    P type fn (x: Int): P { P({x: add(x, k)}) }, (a: Int, b: Int): P { P({x: a}) }
    A type Int where is-ok(P(%, 2))
    B type Int where eq(P({x: %}).x, 1)
    C type Int where eq(P(x: %).x, 1)
    [is-ok(A(q)), is-ok(B(q)), is-ok(C(q)), is-ok(B(add(q, 1))), P(q).x]
}
f(1)";
        assert_same_in_every_mode(source, &val!([true, true, true, false, 6]));
    }

    #[test]
    fn pr409_r6_block_functions_keep_their_own_parameter_checks() {
        // Each block's `pc` checks its own argument: 2 passes the first
        // block's and would fail the second's.
        let source = "::t ns
id fn (x: Any): Any { x }
r1 {
    pc fn (n: Int where gt(%, 0)): Int { n }
    [pc(2), is-err(pc(id(0)))]
}
r2 {
    pc fn (n: Int where gt(%, 10)): Int { n }
    [pc(20), is-err(pc(id(2)))]
}
[r1, r2]";
        assert_same_in_every_mode(source, &val!([[2, true], [20, true]]));
    }

    #[test]
    fn pr409_r6_helpers_declared_before_a_variable_call_the_outer_function() {
        // `ok-len` was compiled before the body bound `length`, so its
        // `length(s)` is the function, in a predicate as in the body.
        let source = "::t ns
f fn (x: Int): Any {
    ok-len fn (s: Str): Bool { gt(length(s), 0) }
    T type Str where ok-len(%)
    length 5
    [T(\"abc\"), is-err(T(lowercase(\"\"))), ok-len(\"a\"), length]
}
f(1)";
        assert_same_in_every_mode(source, &val!(["abc", true, true, 5]));
    }

    #[test]
    fn pr409_r6_literal_types_with_quotes_and_backslashes() {
        // A quote or backslash in a literal type means the same to a field,
        // a parameter and the checker, at the top of a namespace and in a
        // body; `|` in a literal next to an escaped quote doesn't split it.
        let source = r#"::t ns
R type { tag: "a\"b" | "z", n: Int }
B type { tag: "a\\b" | "z", n: Int }
g fn (v: "x\"y" | "p|q"): Str { v }
f fn (n: Int): Vec {
    L type { tag: "a\"b" | "z", n: Int }
    h fn (v: "x\"y" | "p|q"): Str { v }
    k fn (v: "a" | "b\\"): Str { v }
    [L({tag: "a\"b", n: 1}).tag, h("x\"y"), h("p|q"), is-err(h(lowercase("NOPE"))), k("b\\"), is-err(k(lowercase("C")))]
}
all fn (): Vec {
    [R({tag: "a\"b", n: 1}).tag, R(tag: "z", n: 1).tag, is-err(R({tag: lowercase("Q"), n: 1})),
     B({tag: "a\\b", n: 1}).tag, is-err(B({tag: concat("a", "b"), n: 1})),
     g("x\"y"), g("p|q"), is-err(g(lowercase("NOPE"))), is-err(g(lowercase("Q"))), f(1)]
}
all()
all()"#;
        assert_same_in_every_mode(
            source,
            &val!([
                "a\"b",
                "z",
                true,
                "a\\b",
                true,
                "x\"y",
                "p|q",
                true,
                true,
                ["a\"b", "x\"y", "p|q", true, "b\\", true]
            ]),
        );
    }

    #[test]
    fn pr409_r6_messages_show_local_variants_and_counted_names_as_written() {
        // A lowercase variant of a local enum, and a second declaration of
        // a name in one body, are shown as written. The address in a
        // literal type stays whole.
        let source = r#"::t ns
id fn (x: Any): Any { x }
f fn (): Vec {
    Kind enum { small(Int), Big }
    Tag type "a@b.c" | "x"
    e1 Kind.small(id("no"))
    e2 Tag(id("q@r.s"))
    [err-value(e1).message, err-value(e2).message]
}
g fn (): Vec {
    Kind enum { small(Int), Big }
    Kind enum { small(Str), Big }
    sq fn (x: Int): Int { x }
    sq fn (x: Str): Str { x }
    e1 Kind.small(id(5))
    e2 sq(id(5))
    [err-value(e1).message, err-value(e2).message, sq("s")]
}
[f(), g()]"#;
        assert_same_in_every_mode(
            source,
            &val!([
                [
                    "constructor of `Kind.small` expected Int, got Str",
                    "constructor of `Tag` must be one of \"a@b.c\" | \"x\""
                ],
                [
                    "constructor of `Kind.small` expected Str, got Int",
                    "parameter `x` of `::t/sq` expected Str, got Int",
                    "s"
                ]
            ]),
        );
    }

    #[test]
    fn pr409_r6_forward_where_helper_is_the_first_later_declaration() {
        // A `where` clause and a call that both name a function declared
        // twice further down reach the same one, the first. After both
        // declarations the name is the second.
        let source = r#"::t ns
f fn (n: Int): Vec {
    g fn (x: Int where okn(%)): Int { x }
    a okn(add(n, 4))
    okn fn (v: Int): Bool { gt(v, 0) }
    okn fn (v: Int): Bool { lt(v, 0) }
    [a, is-err(g(add(n, 4))), is-err(g(sub(0, n))), okn(5)]
}
f(1)
f(1)"#;
        assert_same_in_every_mode(source, &val!([true, false, true, false]));
    }

    #[test]
    fn pr409_r6_local_function_arity_is_checked_and_named_as_written() {
        // A call of a local function with one fixed signature by another
        // count is an `arity-mismatch`, as a top-level function's is, and
        // names the function as written although a namespace function
        // shares the name.
        let by_name = r#"::s ns
two fn (a: Int): Str { "top1" }, (a: Int, b: Int): Str { "top2" }
h fn (): Any {
    two fn (a: Int): Str { "loc1" }
    two(1, 2)
}
h()"#;
        assert_fails_in_every_mode(
            by_name,
            "Function 'two' expects 1 arguments, but 2 were provided",
        );
        // Through a value the count is known only when the call runs.
        let by_value = r#"::s ns
two fn (a: Int): Str { "top1" }, (a: Int, b: Int): Str { "top2" }
h fn (): Any {
    two fn (a: Int): Str { "loc1" }
    g two
    g(1, 2)
}
h()"#;
        assert_fails_in_every_mode(by_value, "Function 'two' expects 1 arguments, got 2");
        let capturing_by_value = r#"::t ns
outer fn (k: Int): Any {
    one fn (a: Any): Any { [a, k] }
    g one
    g("a", "b", "c")
}
outer(1)"#;
        assert_fails_in_every_mode(
            capturing_by_value,
            "Function 'one' expects 1 arguments, got 3",
        );
        // Calls the check leaves alone: a piped or spread argument, a rest
        // parameter and a function of several signatures.
        let fitting = r#"::s ns
h fn (): Any {
    one fn (a: Int): Str { "loc1" }
    v fn (a: Int, ...rest: Int): Int { add(a, length(rest)) }
    m fn (a: Int): Int { a }, (a: Int, b: Int): Int { add(a, b) }
    xs [1]
    [one(1), 1 |> one(), one(...xs), v(1), v(1, 2, 3), m(1), m(1, 2)]
}
h()"#;
        assert_same_in_every_mode(fitting, &val!(["loc1", "loc1", "loc1", 1, 3, 1, 3]));
    }

    #[test]
    fn pr409_r5_mid_loop_tco_to_jit_preserves_closure_link() {
        let source = r#"::t ns
rebind fn (y: Int): Any {
    walk fn (n: Int): Any {
        if(lte(n, 0), y, walk(sub(n, 1)))
    }, (y: Int, n: Int): Any {
        walk(n)
    }
    walk(999, 120)
}
rebind(7)"#;
        assert_same_in_every_mode(source, &val!(7));
    }

    /// A closure made before a function it calls was declared takes that
    /// function from the call that made it. Another call of the same body
    /// that the closure passes through holds a function of the same name,
    /// which is not the closure's.
    #[test]
    fn pr409_r6_late_closure_is_completed_by_its_own_call_only() {
        let source = r#"::t ns
f fn (x: Int, prev: Any): Any {
    a fn (): Int { b() }
    r if(is-null(prev), f(add(x, 100), a), prev)
    b fn (): Int { x }
    r
}
collect fn (n: Int, acc: Vec): Vec {
    show fn (): Str { fmt(n) }
    r if(gt(n, 1), collect(sub(n, 1), [...acc, show]), [...acc, show])
    fmt fn (v: Int): Str { `item ${v} of level ${n}` }
    r
}
inner fn (x: Int): Any {
    g fn (n: Int, prev: Any): Any {
        a fn (): Int { b() }
        r if(is-null(prev), g(add(n, 100), a), prev)
        b fn (): Int { add(n, x) }
        r
    }
    g(1, null)
}
both fn (y: Int, prev: Any): Any {
    even fn (n: Int): Any { if(eq(n, 0), ["e", y], odd(sub(n, 1))) }
    r if(is-null(prev), both(add(y, 100), even), prev)
    odd fn (n: Int): Any { if(eq(n, 0), ["o", y], even(sub(n, 1))) }
    [r, even]
}
all fn (): Vec {
    g f(1, null)
    h inner(1000)
    r both(1, null)
    e1 r[0][0]
    e101 r[0][1]
    [g(), map(collect(3, []), (s) { s() }), h(), e1(5), e1(6), e101(5), e101(6)]
}
all()
all()"#;
        assert_same_in_every_mode(
            source,
            &val!([
                1,
                ["item 3 of level 3", "item 2 of level 2", "item 1 of level 1"],
                1001,
                ["o", 1],
                ["e", 1],
                ["o", 101],
                ["e", 101]
            ]),
        );
        // The twin: the call that made the closure completes it.
        let own = r#"::t ns
f fn (x: Int): Any {
    a fn (): Int { b() }
    b fn (): Int { x }
    a
}
all fn (): Vec {
    g f(1)
    h f(101)
    [g(), h()]
}
all()
all()"#;
        assert_same_in_every_mode(own, &val!([1, 101]));
    }

    /// A call that made no closure ahead of a declaration returns its result
    /// as it is: what a call costs doesn't grow with what it returns. The
    /// two runs differ only in the Vec the loop's calls return.
    #[test]
    fn pr409_r6_return_does_not_walk_the_result() {
        let source = |returned: &str| {
            format!(
                r#"::t ns
pick fn (v: Vec, i: Int): Vec {{ v }}
tagged fn (rows: Vec, i: Int): Vec {{
    extra parallel {{
        a add(i, 1)
        b add(i, 2)
    }}
    rows
}}
loop fn (v: Vec, i: Int, acc: Int): Int {{
    cond {{
        eq(i, 0) => {{ acc }}
        => {{
            r pick(v, i)
            loop(v, sub(i, 1), add(acc, length(r)))
        }}
    }}
}}
big map(range(200000), (i) {{ [i, {{a: i}}] }})
[loop({returned}, 4000, 0), length(tagged({returned}, 1)), length(reduce(range(4000), (acc, i) {{ {returned} }}, []))]"#
            )
        };
        let timed = |returned: &str| {
            let start = std::time::Instant::now();
            let out = compile_and_run_with_std_conf(
                &source(returned),
                Some(val!({"jit": {"mode": "disabled"}})),
            )
            .expect("runs");
            (out, start.elapsed())
        };
        let (small_out, small) = timed("[1]");
        let (big_out, big) = timed("big");
        assert_eq!(small_out, val!([4000, 1, 1]));
        assert_eq!(big_out, val!([800000000, 200000, 200000]));
        assert!(
            big < small * 3 + std::time::Duration::from_secs(1),
            "returning a large Vec took {big:?}, a small one {small:?}"
        );
    }

    /// Functions declared in a body that call each other go on doing so at
    /// any depth once the body has returned one of them.
    #[test]
    fn pr409_r6_escaped_mutual_recursion_reaches_any_depth() {
        let source = r#"::t ns
z 999
call fn (g: Fn, n: Int): Any { g(n) }
two fn (y: Int, z: Int): Any {
    even fn (n: Int): Any { if(eq(n, 0), ["e", y], odd(sub(n, 1))) }
    odd fn (n: Int): Any { if(eq(n, 0), ["o", z], even(sub(n, 1))) }
    {e: even, o: odd}
}
flag fn (y: Int): Any {
    even fn (n: Int): Bool { if(eq(n, 0), eq(y, 1), odd(sub(n, 1))) }
    odd fn (n: Int): Bool { if(eq(n, 0), false, even(sub(n, 1))) }
    even
}
three fn (p: Int, q: Int, r: Int): Any {
    a fn (n: Int): Any { if(eq(n, 0), ["a", p], b(sub(n, 1))) }
    b fn (n: Int): Any { if(eq(n, 0), ["b", q], c(sub(n, 1))) }
    c fn (n: Int): Any { if(eq(n, 0), ["c", r], a(sub(n, 1))) }
    {a: a, b: b, c: c}
}
bound-between fn (y: Int): Any {
    even fn (n: Int): Any { if(eq(n, 0), ["e", y], odd(sub(n, 1))) }
    z add(y, 1)
    odd fn (n: Int): Any { if(eq(n, 0), ["o", z], even(sub(n, 1))) }
    even
}
passed-on fn (y: Int, z: Int): Any {
    even fn (n: Int): Any { if(eq(n, 0), ["e", y], call(odd, sub(n, 1))) }
    odd fn (n: Int): Any { if(eq(n, 0), ["o", z], first(map([sub(n, 1)], even))) }
    even
}
all fn (): Vec {
    m two(1, 2)
    e m.e
    o m.o
    t flag(1)
    m3 three(1, 2, 3)
    a m3.a
    b m3.b
    c m3.c
    s bound-between(1)
    s10 bound-between(10)
    p passed-on(1, 2)
    [[e(4), e(5), e(10), o(3), o(4), e(41)],
     map([0, 2, 4, 6, 8, 40], t),
     [a(0), a(1), a(2), a(30), b(31), c(32), a(41)],
     [s(1), s(9), s(41), s10(7), s(8)],
     [p(4), p(5), p(12)]]
}
all()
all()"#;
        assert_same_in_every_mode(
            source,
            &val!([
                [["e", 1], ["o", 2], ["e", 1], ["e", 1], ["o", 2], ["o", 2]],
                [true, true, true, true, true, true],
                [["a", 1], ["b", 2], ["c", 3], ["a", 1], ["c", 3], ["b", 2], ["c", 3]],
                [["o", 2], ["o", 2], ["o", 2], ["o", 11], ["e", 1]],
                [["e", 1], ["o", 2], ["e", 1]]
            ]),
        );
        // The twin: the same functions called while their body runs.
        let live = r#"::t ns
two fn (y: Int, z: Int): Any {
    even fn (n: Int): Any { if(eq(n, 0), ["e", y], odd(sub(n, 1))) }
    odd fn (n: Int): Any { if(eq(n, 0), ["o", z], even(sub(n, 1))) }
    [even(4), even(7), odd(6), odd(9)]
}
two(1, 2)"#;
        assert_same_in_every_mode(live, &val!([["e", 1], ["o", 2], ["o", 2], ["e", 1]]));
    }

    /// A closure made before a function it calls was declared is completed
    /// wherever it leaves its body: inside another lambda's captures, in the
    /// branches of a parallel flow, made by a call nested in the body, or as
    /// an argument of the body's tail call.
    #[test]
    fn pr409_r6_late_closure_is_completed_inside_what_holds_it() {
        let source = r#"::t ns
y 999
wrapped fn (x: Int): Fn {
    a fn (): Int { b() }
    w () { a() }
    y add(x, 10)
    b fn (): Int { y }
    w
}
direct fn (x: Int): Fn {
    a fn (): Int { b() }
    y add(x, 10)
    b fn (): Int { y }
    a
}
mapped fn (x: Int): Any {
    a fn (): Int { b() }
    y add(x, 10)
    b fn (): Int { y }
    pmap([1, 2], (i) { add(i, a()) })
}
branches fn (x: Int): Any {
    a fn (): Int { b() }
    y add(x, 10)
    b fn (): Int { y }
    parallel {
        p a()
        q map([1, 2], (i) { add(i, a()) })
    }
}
in-lazy fn (x: Int, c: Bool): Fn {
    ws if(c, [() { b() }], [() { 0 }])
    y add(x, 10)
    b fn (): Int { y }
    ws[0]
}
in-nested fn (x: Int): Vec {
    mk fn (n: Int): Any {
        a fn (): Int { add(n, b()) }
        a
    }
    a1 mk(100)
    y add(x, 10)
    b fn (): Int { y }
    [a1, mk(200)]
}
tail fn (x: Int, prev: Any): Any {
    a fn (): Int { b() }
    y add(x, 10)
    b fn (): Int { y }
    if(is-null(prev), tail(add(x, 100), a), [prev, a])
}
in-branches fn (x: Int): Any {
    r parallel {
        p () { b() }
        q [() { b() }]
    }
    y add(x, 10)
    b fn (): Int { y }
    [r.p, r.q[0]]
}
in-callback fn (x: Int): Vec {
    fs map([1, 2], (i) { () { add(i, b()) } })
    y add(x, 10)
    b fn (): Int { y }
    fs
}
in-arm fn (x: Int, c: Bool): Any {
    a fn (): Int { b() }
    r cond {
        c => {
            y add(x, 10)
            b fn (): Int { y }
            a
        }
        => { a }
    }
    r
}
chain fn (x: Int): Fn {
    a fn (): Int { add(1, b()) }
    b fn (): Int { add(10, c()) }
    y add(x, 100)
    c fn (): Int { y }
    a
}
all fn (): Vec {
    w wrapped(5)
    a direct(5)
    l in-lazy(5, true)
    n in-nested(5)
    n0 n[0]
    n1 n[1]
    t tail(1, null)
    t0 t[0]
    t1 t[1]
    pb in-branches(5)
    pb0 pb[0]
    pb1 pb[1]
    cb in-callback(5)
    cb0 cb[0]
    cb1 cb[1]
    arm in-arm(5, true)
    ch chain(5)
    [[a(), w(), mapped(5), branches(5), l(), n0(), n1(), t0(), t1()],
     [pb0(), pb1(), cb0(), cb1(), arm(), ch()]]
}
all()
all()"#;
        assert_same_in_every_mode(
            source,
            &val!([
                [15, 15, [16, 17], {"p": 15, "q": [16, 17]}, 15, 115, 215, 11, 111],
                [15, 15, 16, 17, 15, 116]
            ]),
        );
    }

    /// A function reaches one declared beside it under a name that carries
    /// a count (`b#2@f`, the second `b` of `f`), with the variables of the
    /// body and not those of its own call.
    #[test]
    fn pr409_r6_sibling_with_a_counted_name_reads_the_body() {
        let source = r#"::t ns
f fn (): Int {
    b fn (): Int { 1 }
    b()
}, (y: Int): Any {
    a fn (y: Str): Any { b() }
    r a("shadow")
    b fn (): Int { y }
    [r, a("shadow2"), a]
}
all fn (): Vec {
    r f(5)
    a r[2]
    [r[0], r[1], a("shadow3"), f()]
}
all()
all()"#;
        assert_same_in_every_mode(source, &val!([5, 5, 5, 1]));
    }

    /// A function with a declaration inside a branch is compiled while
    /// nothing outside the branch names the declaration, and left to the
    /// interpreter when something does.
    #[test]
    fn pr409_r6_declaration_in_a_branch_compiles_when_it_stays_there() {
        let source = r#"::t ns
within fn (n: Int, k: Int): Int {
    cond {
        gt(n, 0) => {
            bump fn (v: Int): Int { add(v, k) }
            bump(n)
        }
        => { 0 }
    }
}
beyond fn (n: Int, k: Int): Int {
    ignored cond {
        gt(n, 0) => {
            bump fn (v: Int): Int { add(v, k) }
            bump(n)
        }
        => { 0 }
    }
    bump(add(ignored, 1))
}
[within(1, 2), within(2, 2), within(3, 2), beyond(1, 2), beyond(2, 2), beyond(3, 2)]"#;
        let (compiler, hot_ast) = compile_with_std(source, false, false).expect("compiles");
        let program = compiler.get_program_arc();
        let id_of = |name: &str| {
            program
                .functions
                .iter()
                .position(|f| f.namespace == "::t" && f.name.rsplit('/').next() == Some(name))
                .unwrap_or_else(|| panic!("{name} is a function"))
                as crate::lang::bytecode::FunctionId
        };
        let (within, beyond) = (id_of("within"), id_of("beyond"));
        let mut vm = VirtualMachine::new(
            program,
            hot_ast,
            compiler.get_function_mapping_arc(),
            compiler.get_core_functions_arc(),
            compiler.get_type_implementations_arc(),
            compiler.get_core_variables_arc(),
            Some(val!({"jit": {"threshold": 1}})),
        );
        let out = vm.execute().expect("runs");
        assert_eq!(out, val!([3, 4, 5, 6, 7, 8]));
        assert!(vm.jit_has_compiled_function(within), "within is compiled");
        assert!(!vm.jit_has_compiled_function(beyond), "beyond is not");
        assert_same_in_every_mode(source, &val!([3, 4, 5, 6, 7, 8]));
    }

    /// A constructor declared in a body, held by reference from before its
    /// declaration, reads the body's variables in compiled code as in the
    /// interpreter.
    #[test]
    fn pr409_r6_reference_to_a_later_local_constructor_reads_the_body() {
        let source = r#"::t ns
f fn (n: Int): Vec {
    Spot type { x: Int }
    c Spot
    k mul(n, 2)
    Spot type fn (a: Int, b: Int): Spot { Spot({x: add(a, add(b, k))}) }
    [c({x: 1}).x, Spot(1, 2).x, c(1, 2).x]
}
[f(100), f(100), f(1)]"#;
        assert_same_in_every_mode(source, &val!([[1, 203, 203], [1, 203, 203], [1, 5, 5]]));
    }

    /// A closure a `pmap` callback makes on a worker reaches a function its
    /// definer declares after the `pmap` the way one a `map` callback makes
    /// does: through the declaration the definer's call made, with the
    /// variables as they were at that declaration. So does a function the
    /// callback holds from before. One the callback calls ahead of its
    /// declaration reads the definer's variables as they are at the `pmap`.
    #[test]
    fn pr409_r6_pmap_worker_closures_reach_what_map_closures_reach() {
        let template = r#"::t ns
lambdas fn (xs: Vec): Any {
    k 1
    rs EACH(xs, (x) { () { add(x, b()) } })
    k add(length(xs), 100)
    b fn (): Int { k }
    rs
}
declared fn (xs: Vec): Any {
    k 1
    rs EACH(xs, (x) {
        a fn (): Int { add(x, b()) }
        {c: a, v: [() { b() }]}
    })
    k 7
    b fn (): Int { k }
    rs
}
nested fn (xs: Vec): Any {
    k 1
    inner () { EACH(xs, (x) { () { add(x, b()) } }) }
    rs inner()
    k 50
    b fn (): Int { k }
    rs
}
held fn (xs: Vec): Any {
    g fn (x: Int): Int { h(x) }
    k 1
    h fn (x: Int): Int { add(x, k) }
    EACH(xs, (i) { g(i) })
}
ahead fn (xs: Vec): Any {
    k 1
    g fn (x: Int): Int { h(x) }
    k 10
    rs EACH(xs, (i) { add(g(i), j()) })
    k 20
    h fn (x: Int): Int { add(x, k) }
    j fn (): Int { mul(k, 100) }
    rs
}
all fn (): Vec {
    xs range(16)
    ls map(lambdas(xs), (c) { c() })
    ds map(declared(xs), (m) {
        g first(m.v)
        add(m.c(), g())
    })
    ns map(nested(xs), (c) { c() })
    [slice(ls, 0, 2), last(ls), slice(ds, 0, 2), last(ns), slice(held(xs), 0, 2), slice(ahead(xs), 0, 2)]
}
all()
all()"#;
        for each in ["pmap", "map"] {
            assert_same_in_every_mode(
                &template.replace("EACH", each),
                &val!([[116, 117], 131, [14, 15], 65, [1, 2], [1010, 1011]]),
            );
        }
    }

    /// A call that reaches a function before the body has declared it runs
    /// the function on the body's variables as they are then, which is what
    /// the declaration is about to capture, not on what the calling sibling
    /// captured at its own declaration. Once the body has returned, the
    /// sibling's captures are what is left.
    #[test]
    fn pr409_r6_stand_in_for_a_later_function_reads_the_live_body() {
        let source = r#"::t ns
direct fn (x: Int): Any {
    y 1
    a fn (): Any { [y, b()] }
    y add(x, 10)
    r a()
    b fn (): Int { y }
    [r, a()]
}
wrapped fn (x: Int): Any {
    y 1
    a fn (): Any { [y, b()] }
    w () { a() }
    y add(x, 10)
    r w()
    b fn (): Int { y }
    [r, w()]
}
escaped fn (x: Int): Any {
    y 1
    a fn (): Any { [y, b()] }
    w () { a() }
    y add(x, 10)
    b fn (): Int { y }
    w
}
all fn (): Vec {
    w escaped(5)
    [direct(5), wrapped(5), w()]
}
all()
all()"#;
        assert_same_in_every_mode(
            source,
            &val!([[[1, 15], [1, 15]], [[1, 15], [1, 15]], [1, 15]]),
        );
    }

    /// A function declared in a `parallel` block that reads the body's
    /// variables has them on the branch that declares it, beside a binding
    /// it doesn't depend on, as it has when it is declared above the block.
    #[test]
    fn pr409_r6_parallel_function_brings_its_captures_to_its_branch() {
        let source = r#"::t ns
with-user fn (n: Int): Vec {
    r parallel {
        h fn (x: Int): Int { add(x, n) }
        a h(1)
        b 1
    }
    g fn (x: Int): Int { h(x) }
    [r.h(2), g(3), r.a, r.b]
}
beside fn (n: Int): Vec {
    r parallel {
        h fn (x: Int): Int { add(x, n) }
        b add(n, 1)
    }
    [r.h(2), h(3), r.b]
}
twin fn (n: Int): Vec {
    h fn (x: Int): Int { add(x, n) }
    r parallel {
        a h(1)
        b add(n, 1)
    }
    g fn (x: Int): Int { h(x) }
    [h(2), g(3), r.a, r.b]
}
all fn (): Vec {
    [with-user(100), beside(100), twin(100)]
}
all()
all()"#;
        assert_same_in_every_mode(
            source,
            &val!([[102, 103, 101, 1], [102, 103, 101], [102, 103, 101, 101]]),
        );
    }

    /// A function declared above a `parallel` block reaches one the block
    /// declares, from a branch that runs beside the declaration and after
    /// the block, as it reaches one declared later in a serial body: on the
    /// body's variables as they are at the block.
    #[test]
    fn pr409_r6_function_declared_in_a_parallel_block_is_reached_from_above() {
        let source = r#"::t ns
plain fn (n: Int): Vec {
    g fn (x: Int): Int { h(x) }
    r parallel {
        h fn (x: Int): Int { add(x, 1) }
        P type { v: Int }
        a g(n)
        b P({v: n}).v
    }
    [r.a, r.b, g(5)]
}
capturing fn (n: Int): Vec {
    k 1
    g fn (x: Int): Int { h(x) }
    k 10
    r parallel {
        h fn (x: Int): Int { add(x, n, k) }
        a g(n)
        b add(n, 1)
        c map([1, 2], (i) { g(i) })
    }
    w () { g(7) }
    [r.a, r.b, r.c, g(5), w]
}
twin fn (n: Int): Vec {
    k 1
    g fn (x: Int): Int { h(x) }
    k 10
    h fn (x: Int): Int { add(x, n, k) }
    a g(n)
    b add(n, 1)
    c map([1, 2], (i) { g(i) })
    w () { g(7) }
    [a, b, c, g(5), w]
}
all fn (): Vec {
    c capturing(1)
    t twin(1)
    cw c[4]
    tw t[4]
    [plain(1), slice(c, 0, 4), cw(), slice(t, 0, 4), tw()]
}
all()
all()"#;
        assert_same_in_every_mode(
            source,
            &val!([
                [2, 1, 6],
                [12, 2, [12, 13], 16],
                18,
                [12, 2, [12, 13], 16],
                18
            ]),
        );
    }

    /// A closure handed to a worker VM (a parallel branch, a `pmap`
    /// callback) reads a variable its definer bound after making it, as a
    /// call of it in the definer's own frames does.
    #[test]
    fn pr409_r6_worker_reads_what_a_held_closure_left_to_its_definer() {
        let source = r#"::t ns
branch fn (n: Int): Vec {
    g () { add(n, k) }
    k 1
    r parallel {
        a g()
        b add(n, 1)
    }
    [r.a, r.b, g()]
}
mapped fn (n: Int): Vec {
    g () { add(n, k) }
    cb (i) { add(i, j, g()) }
    k 1
    j 100
    [slice(pmap(range(16), cb), 0, 2), slice(map(range(16), cb), 0, 2)]
}
all fn (): Vec {
    [branch(1), mapped(1)]
}
all()
all()"#;
        assert_same_in_every_mode(
            source,
            &val!([[2, 2, 2], [[102, 103], [102, 103]]]),
        );
    }

    /// A closure made ahead of a function's declaration, by a lambda the
    /// body calls or in an arm of a `cond`, reaches the declaration its
    /// body's call made once that call has returned it, whichever call
    /// that is: a function's, a lambda's, a `map` callback's.
    #[test]
    fn pr409_r6_closure_made_ahead_reaches_the_declaration_its_call_made() {
        let through_a_lambda = r#"::t ns
y 999
top fn (x: Int): Any {
    mk () { (i) { () { add(i, b()) } } }
    g mk()
    l g(1)
    y add(x, 10)
    b fn (): Int { y }
    l
}
outer fn (x: Int): Any {
    inner fn (k: Int): Any {
        mk () { (i) { () { add(i, b()) } } }
        g mk()
        l g(1)
        y add(x, k)
        b fn (): Int { y }
        l
    }
    inner(10)
}
in-lambda fn (x: Int): Any {
    inner (k) {
        mk () { (i) { () { add(i, b()) } } }
        g mk()
        l g(1)
        y add(x, k)
        b fn (): Int { y }
        l
    }
    inner(10)
}
through-map fn (x: Int): Any {
    inner fn (k: Int): Any {
        gs map([1], (j) { (i) { () { add(i, b()) } } })
        g gs[0]
        l g(1)
        y add(x, k)
        b fn (): Int { y }
        l
    }
    inner(10)
}
all fn (): Vec {
    t top(5)
    o outer(5)
    l in-lambda(5)
    m through-map(5)
    [t(), o(), l(), m()]
}
all()
all()"#;
        assert_same_in_every_mode(through_a_lambda, &val!([16, 16, 16, 16]));

        // DECLARED stands where the declaration is: after the closure is
        // made, or before it (the ordered twin).
        let in_an_arm = r#"::t ns
y 999
via-arm fn (x: Int): Any {
    inner fn (k: Int): Any {
        EARLY
        g cond {
            gt(k, 0) => { (i) { () { add(i, b()) } } }
            => { (i) { () { 0 } } }
        }
        l g(1)
        LATE
        l
    }
    inner(10)
}
via-map fn (x: Int): Any {
    map([10, 20], (k) {
        EARLY
        g cond {
            gt(k, 0) => { (i) { () { add(i, b()) } } }
            => { (i) { () { 0 } } }
        }
        l g(1)
        LATE
        l
    })
}
all fn (): Vec {
    a via-arm(5)
    m via-map(5)
    m0 m[0]
    m1 m[1]
    [a(), m0(), m1()]
}
all()
all()"#;
        let declaration = "y add(x, k)\n        b fn (): Int { y }";
        for (early, late) in [("", declaration), (declaration, "")] {
            assert_same_in_every_mode(
                &in_an_arm.replace("EARLY", early).replace("LATE", late),
                &val!([16, 16, 26]),
            );
        }
    }

    /// A closure a `pmap` callback makes on a worker, alone or inside what
    /// the callback returns, reaches a function its definer declares after
    /// the `pmap`, as one a `map` callback makes does and as it would were
    /// the function declared first.
    #[test]
    fn pr409_r6_worker_made_closure_reaches_a_later_declaration() {
        let template = r#"::t ns
y 999
plain fn (x: Int): Vec {
    EARLY
    fs EACH(range(200), (i) { () { add(i, b()) } })
    LATE
    [fs[0], fs[199]]
}
held fn (x: Int): Any {
    a fn (): Int { b() }
    y add(x, 10)
    b fn (): Int { y }
    r EACH(range(200), (i) { add(i, a()) })
    [r[0], r[199]]
}
nested fn (x: Int): Any {
    mk fn (i: Int): Any { () { add(i, b()) } }
    EARLY
    fs EACH(range(200), (i) { mk(i) })
    LATE
    [fs[0], fs[199]]
}
in-parallel fn (x: Int): Any {
    EARLY
    r parallel {
        p EACH(range(200), (i) { () { add(i, b()) } })
        q 1
    }
    LATE
    [r.p[0], r.p[199]]
}
wrapped fn (x: Int): Any {
    EARLY
    fs EACH(range(200), (i) { {k: [() { add(i, b()) }]} })
    LATE
    [fs[0].k[0], fs[199].k[0]]
}
all fn (): Vec {
    [held(5), ...map([plain(5), nested(5), in-parallel(5), wrapped(5)], (pair) {
        low pair[0]
        high pair[1]
        [low(), high()]
    })]
}
all()
all()"#;
        let declaration = "y add(x, 10)\n    b fn (): Int { y }";
        for each in ["pmap", "map"] {
            for (early, late) in [("", declaration), (declaration, "")] {
                assert_same_in_every_mode(
                    &template
                        .replace("EACH", each)
                        .replace("EARLY", early)
                        .replace("LATE", late),
                    &val!([[15, 214], [15, 214], [15, 214], [15, 214], [15, 214]]),
                );
            }
        }
    }

    /// Functions of one body that call each other do so at any depth once
    /// one has escaped, when they are declared in different scopes of the
    /// body and when each hands the other on as a value.
    #[test]
    fn pr409_r6_escaped_siblings_reach_each_other_across_scopes() {
        let across_an_arm = r#"::t ns
z 999
f fn (y: Int, c: Bool): Any {
    even fn (n: Int): Any { if(eq(n, 0), ["e", y], odd(sub(n, 1))) }
    r cond {
        c => {
            z add(y, 1)
            odd fn (n: Int): Any { if(eq(n, 0), ["o", z], even(sub(n, 1))) }
            even
        }
        => { even }
    }
    r
}
all fn (): Vec {
    e f(1, true)
    [e(0), e(1), e(2), e(3), e(5), e(7), e(41)]
}
all()
all()"#;
        // The twin: both declared in the arm, in order.
        let in_one_arm = r#"::t ns
z 999
f fn (y: Int, c: Bool): Any {
    r cond {
        c => {
            z add(y, 1)
            odd fn (n: Int): Any { if(eq(n, 0), ["o", z], even(sub(n, 1))) }
            even fn (n: Int): Any { if(eq(n, 0), ["e", y], odd(sub(n, 1))) }
            even
        }
        => { 0 }
    }
    r
}
all fn (): Vec {
    e f(1, true)
    [e(0), e(1), e(2), e(3), e(5), e(7), e(41)]
}
all()
all()"#;
        for source in [across_an_arm, in_one_arm] {
            assert_same_in_every_mode(
                source,
                &val!([
                    ["e", 1],
                    ["o", 2],
                    ["e", 1],
                    ["o", 2],
                    ["o", 2],
                    ["o", 2],
                    ["o", 2]
                ]),
            );
        }

        let expected = val!([
            ["ping", 1, 3],
            ["pong", 2, 3],
            ["ping", 1, 3],
            ["pong", 2, 3],
            ["pong", 2, 3],
            ["ping", 1, 3],
            ["pong", 2, 3],
            ["ping", 1, 3]
        ]);
        let escaped = r#"::t ns
z 999
y 888
make fn (y: Int, z: Int): Map {
    ping fn (n: Int): Any { if(gte(n, 3), ["ping", y, n], {next: pong, n: add(n, 1)}) }
    pong fn (n: Int): Any { if(gte(n, 3), ["pong", z, n], {next: ping, n: add(n, 1)}) }
    {a: ping, b: pong}
}
drive fn (s: Any, n: Int): Any {
    r s(n)
    if(is-vec(r), r, drive(r.next, r.n))
}
all fn (): Vec {
    m make(1, 2)
    [drive(m.a, 3), drive(m.a, 2), drive(m.a, 1), drive(m.a, 0), drive(m.b, 3), drive(m.b, 2), drive(m.b, 1), drive(m.b, 0)]
}
all()
all()"#;
        assert_same_in_every_mode(escaped, &expected);
        // The twin: driven while the body is live.
        let live = r#"::t ns
z 999
y 888
drive fn (s: Any, n: Int): Any {
    r s(n)
    if(is-vec(r), r, drive(r.next, r.n))
}
make fn (y: Int, z: Int): Any {
    ping fn (n: Int): Any { if(gte(n, 3), ["ping", y, n], {next: pong, n: add(n, 1)}) }
    pong fn (n: Int): Any { if(gte(n, 3), ["pong", z, n], {next: ping, n: add(n, 1)}) }
    m {a: ping, b: pong}
    [drive(m.a, 3), drive(m.a, 2), drive(m.a, 1), drive(m.a, 0), drive(m.b, 3), drive(m.b, 2), drive(m.b, 1), drive(m.b, 0)]
}
make(1, 2)
make(1, 2)"#;
        assert_same_in_every_mode(live, &expected);
    }

    /// A closure called while its body is still running reaches a function
    /// declared since it was made through that declaration, with the
    /// variables as they were there, as it does once the body has returned.
    #[test]
    fn pr409_r6_closure_called_in_its_body_reaches_a_declaration_made_since() {
        let source = r#"::t ns
direct fn (x: Int): Any {
    g () { b() }
    y add(x, 10)
    b fn (): Int { y }
    g()
}
nested fn (x: Int): Any {
    h () { () { b() } }
    g h()
    y add(x, 10)
    b fn (): Int { y }
    g()
}
mapped fn (x: Int): Any {
    fs map(range(3), (i) { () { add(i, b()) } })
    y add(x, 10)
    b fn (): Int { y }
    g last(fs)
    g()
}
rebound fn (xs: Vec, live: Bool): Any {
    k 1
    rs map(xs, (x) { () { add(x, b()) } })
    k 100
    b fn (): Int { k }
    k 1000
    c rs[0]
    if(live, c(), c)
}
all fn (): Vec {
    escaped rebound([0, 1], false)
    [direct(5), nested(5), mapped(5), rebound([0, 1], true), escaped()]
}
all()
all()"#;
        assert_same_in_every_mode(source, &val!([15, 15, 17, 100, 100]));
    }

    /// A function declared in an arm the call didn't take is called as one
    /// declared in the arm it took is, whether or not it reads the body: the
    /// call runs the function over the variables in reach, from the body,
    /// from a function declared above it, and from that function after the
    /// body has returned it. It fails only for a variable the arm would
    /// have bound.
    #[test]
    fn pr409_r6_function_of_an_arm_not_taken_is_called_like_one_taken() {
        let template = r#"::t ns
f fn (x: Int): Any {
    k 10
    a fn (): Any { b() }
    c cond {
        gt(x, 100) => {
            y add(x, 1)
            b fn (): Int { BODY }
            1
        }
        => { 2 }
    }
    USE
}
r f(5)
s f(500)
[CALL_R, CALL_S]"#;
        for (usage, call_r, call_s) in [("b()", "r", "s"), ("a()", "r", "s"), ("a", "r()", "s()")] {
            let source = template
                .replace("USE", usage)
                .replace("CALL_R", call_r)
                .replace("CALL_S", call_s);
            // One reading the body and one reading nothing agree.
            assert_same_in_every_mode(&source.replace("BODY", "add(k, 1)"), &val!([11, 11]));
            assert_same_in_every_mode(&source.replace("BODY", "11"), &val!([11, 11]));
            assert_fails_in_every_mode(&source.replace("BODY", "y"), "Variable 'y' not found");
        }
    }

    /// A body whose only function declared ahead of its use is one calling
    /// itself keeps nothing for its return to do: what a call of it costs
    /// doesn't grow with what it returns. The two runs differ only in the
    /// Vec the loop's calls return.
    #[test]
    fn pr409_r6_self_recursive_local_function_adds_nothing_to_a_return() {
        let source = |returned: &str| {
            format!(
                r#"::t ns
pick fn (v: Vec, i: Int): Vec {{
    go fn (n: Int, acc: Int): Int {{ if(lte(n, 0), acc, go(sub(n, 1), add(acc, i))) }}
    k go(2, 0)
    v
}}
loop fn (v: Vec, i: Int, acc: Int): Int {{
    cond {{
        eq(i, 0) => {{ acc }}
        => {{
            r pick(v, i)
            loop(v, sub(i, 1), add(acc, length(r)))
        }}
    }}
}}
big map(range(200000), (i) {{ [i, {{a: i}}] }})
loop({returned}, 4000, 0)"#
            )
        };
        let timed = |returned: &str| {
            let start = std::time::Instant::now();
            let out = compile_and_run_with_std_conf(
                &source(returned),
                Some(val!({"jit": {"mode": "disabled"}})),
            )
            .expect("runs");
            (out, start.elapsed())
        };
        let (small_out, small) = timed("[1]");
        let (big_out, big) = timed("big");
        assert_eq!(small_out, val!(4000));
        assert_eq!(big_out, val!(800000000));
        assert!(
            big < small * 3 + std::time::Duration::from_secs(1),
            "returning a large Vec took {big:?}, a small one {small:?}"
        );
    }

    /// A function declared in a parallel block may call itself, have more
    /// than one signature or be variadic, and name its parameters as the
    /// block names its bindings: none of that makes its binding wait for
    /// itself or for a binding that reads it. A lambda's parameters are its
    /// own in the same way.
    #[test]
    fn pr409_r6_parallel_block_function_does_not_depend_on_its_own_names() {
        let source = r#"::t ns
recursive fn (n: Int): Vec {
    r parallel {
        count fn (i: Int, acc: Int): Int {
            cond {
                eq(i, 0) => { acc }
                => { count(sub(i, 1), add(acc, n)) }
            }
        }
        b add(n, 1)
    }
    [r.b, count(20000, 0), r.count(2, 0)]
}
signatures fn (k: Int): Any {
    r parallel {
        ms fn (n: Int): Int { n }, (a: Int, b: Int): Int { add(a, b, k) }
        a ms(1, 2)
    }
    [r.a, ms(3, 4)]
}
variadic fn (k: Int): Any {
    r parallel {
        vr fn (a: Int, ...rest: Int): Int { add(a, length(rest), k) }
        a vr(1, 2)
    }
    [r.a, vr(3)]
}
lambdas fn (k: Int): Any {
    r parallel {
        g (a) { add(a, k) }
        a g(1)
        b map([1, 2], (a) { add(a, 1) })
    }
    [r.a, r.b]
}
[recursive(2), signatures(10), variadic(10), lambdas(10)]"#;
        assert_same_in_every_mode(
            source,
            &val!([[3, 40000, 4], [13, 17], [12, 13], [11, [2, 3]]]),
        );
    }

    /// A type declared in a parallel block of a body is the type a serial
    /// block's declaration makes: named for its declaration, so two of them
    /// with constructors of their own stay two types.
    #[test]
    fn pr409_r6_parallel_block_type_is_named_as_a_serial_block_type_is() {
        let template = r#"::t ns
f fn (k: Int): Any {
    r BLOCK {
        P type { x: Int }
        P type fn (x: Int): P { P({x: add(x, 1)}) }
        Q type { x: Int }
        Q type fn (x: Int): Q { Q({x: add(x, 2)}) }
        a P(1)
        b Q(1)
        RESULT
    }
    c P(5)
    d Q(5)
    [`${r.a} ${r.b} ${c} ${d}`, is-type(c, P), is-type(d, P), is-type(c, Q), is-type(r.a, P), is-type(r.a, Q), is-type(Q({x: 1}), P)]
}
f(10)"#;
        for (block, result) in [("parallel", ""), ("", "{a, b}")] {
            assert_same_in_every_mode(
                &template.replace("BLOCK", block).replace("RESULT", result),
                &val!([
                    "::t/P@f({x: 2}) ::t/Q@f({x: 3}) ::t/P@f({x: 6}) ::t/Q@f({x: 7})",
                    true,
                    false,
                    false,
                    true,
                    false,
                    false
                ]),
            );
        }
    }

    /// Functions and a type declared in a parallel block at the top of a
    /// namespace are what a serial block there declares: the functions
    /// recur, keep their signatures and are values, the type has its name.
    #[test]
    fn pr409_r6_top_level_parallel_block_declares_as_a_serial_block_does() {
        let template = r#"::t ns
k 10
r BLOCK {
    sq fn (n: Int): Int { add(mul(n, n), k) }
    count fn (i: Int, acc: Int): Int {
        cond {
            eq(i, 0) => { acc }
            => { count(sub(i, 1), add(acc, 1)) }
        }
    }
    ms fn (n: Int): Int { n }, (a: Int, b: Int): Int { add(a, b, k) }
    P type { x: Int }
    a sq(3)
    b count(20000, 0)
    c [ms(1), ms(1, 2)]
    p P({x: 1})
    RESULT
}
[r.a, r.b, r.c, `${r.p}`, sq(2), count(5, 0), ms(4), map([1, 2], sq), is-type(r.p, P)]"#;
        for (block, result) in [("parallel", ""), ("", "{a, b, c, p}")] {
            assert_same_in_every_mode(
                &template.replace("BLOCK", block).replace("RESULT", result),
                &val!([
                    19,
                    20000,
                    [1, 13],
                    "::t/P({x: 1})",
                    14,
                    5,
                    4,
                    [11, 14],
                    true
                ]),
            );
        }
    }

    /// A function declared in a body doesn't read a variable the body binds
    /// after it: the name means in the function what it meant at the
    /// declaration (here the namespace's variable), whether the function is
    /// called by name, through its value, or after the body has returned
    /// it. A lambda bound in its place reads the same. A name that meant
    /// nothing at the declaration is read by name where the call runs, by
    /// both.
    #[test]
    fn pr409_r6_local_function_does_not_read_a_variable_bound_after_it() {
        let template = r#"::t ns
later 99
known fn (x: Int): Any {
    rd LATER
    a rd()
    later 7
    v rd
    [a, rd(), later, v(), map([1], (i) { rd() })]
}
unknown fn (x: Int): Any {
    rd UNKNOWN
    k 7
    rd()
}
returned fn (x: Int): Any {
    rd LATER
    later 7
    rd
}
escaped returned(1)
[known(1), unknown(1), escaped()]"#;
        for (later, unknown) in [
            ("fn (): Any { later }", "fn (): Any { k }"),
            ("() { later }", "() { k }"),
        ] {
            assert_same_in_every_mode(
                &template
                    .replace("LATER", later)
                    .replace("UNKNOWN", unknown),
                &val!([[99, 99, 7, 99, [99]], 7, 99]),
            );
        }
        let recursive = r#"::t ns
later 99
f fn (x: Int): Any {
    rd fn (n: Int): Any { if(gt(n, 0), rd(sub(n, 1)), later) }
    a rd(3)
    later 7
    [a, rd(3), later]
}
f(1)"#;
        assert_same_in_every_mode(recursive, &val!([99, 99, 7]));
    }

    /// A record field whose type is declared in the body, with a
    /// constructor of its own that reads the body's variables, is built by
    /// that constructor with those variables: from the body, from a
    /// function declared there, through a record that holds the record, and
    /// from a function declared ahead of the types once the body has
    /// returned it.
    #[test]
    fn pr409_r6_field_of_a_local_type_is_built_by_its_constructor_in_the_body() {
        let live = r#"::t ns
f fn (k: Int): Any {
    P type { x: Int }
    P type fn (x: Int): P { P({x: add(x, k)}) }
    Q type { p: P, n: Int }
    R type { q: Q }
    g fn (v: Int): Any { Q({p: v, n: 1}).p.x }
    [Q({p: 3, n: 1}).p.x, g(4), map([5], g), Q({p: P(3), n: 1}).p.x, Q({p: {x: 3}, n: 1}).p.x, R({q: Q({p: 1, n: 1})}).q.p.x]
}
[f(10), f(20)]"#;
        assert_same_in_every_mode(
            live,
            &val!([[13, 14, [15], 13, 3, 11], [23, 24, [25], 23, 3, 21]]),
        );
        let escaped = r#"::t ns
f fn (k: Int): Any {
    g fn (v: Int): Any { Q({p: v, n: 1}).p.x }
    P type { x: Int }
    P type fn (x: Int): P { P({x: add(x, k)}) }
    Q type { p: P, n: Int }
    [g(3), g]
}
r f(10)
g r[1]
[r[0], g(4), g(5)]"#;
        assert_same_in_every_mode(escaped, &val!([13, 14, 15]));
    }

    /// The closure of a type declared in a body holds the types declared
    /// there that its fields name, so a value of it is built with their
    /// constructors wherever the type has gone: returned from the body,
    /// inside a lambda, on a `pmap` worker, and when the field's type is
    /// declared further down the body. A type whose field types have no
    /// constructor reading the body builds the same values.
    #[test]
    fn pr409_r6_local_type_takes_its_field_types_where_it_goes() {
        let escaped = r#"::t ns
f fn (k: Int): Any {
    P type { x: Int }
    P type fn (x: Int): P { P({x: add(x, k)}) }
    Q type { p: P, n: Int }
    R type { qs: Vec<Q>, o: Q? }
    mk (v) { Q({p: v, n: 1}) }
    deep (v) { R({qs: [{p: v, n: 1}], o: {p: add(v, 1), n: 2}}) }
    [mk, deep, pmap([1, 2], (i) { Q({p: i, n: 1}).p.x }), Q({p: 3, n: 1}).p.x]
}
r f(10)
mk r[0]
deep r[1]
d deep(3)
[mk(3).p.x, first(d.qs).p.x, d.o.p.x, r[2], r[3], pmap([1, 2], (i) { mk(i).p.x })]"#;
        assert_same_in_every_mode(escaped, &val!([13, 13, 14, [11, 12], 13, [11, 12]]));
        let declared_below = r#"::t ns
f fn (k: Int): Any {
    Q type { p: P, n: Int }
    P type { x: Int }
    P type fn (x: Int): P { P({x: add(x, k)}) }
    (v) { Q({p: v, n: 1}) }
}
mk f(10)
[mk(3).p.x, pmap([1, 2], (i) { mk(i).p.x })]"#;
        assert_same_in_every_mode(declared_below, &val!([13, [11, 12]]));
        let plain = r#"::t ns
f fn (k: Int): Any {
    P type { x: Int }
    Q type { p: P, n: Int }
    T type { l: T?, v: Int }
    mk (v) { Q({p: {x: v}, n: k}) }
    t T({l: {l: null, v: 1}, v: 2})
    [mk, t.l.v, Q({p: {x: 1}, n: 2}).p.x]
}
o f(10)
mk o[0]
[mk(5).p.x, mk(5).n, o[1], o[2], pmap([1, 2], (i) { mk(i).p.x })]"#;
        assert_same_in_every_mode(plain, &val!([5, 10, 1, 1, [1, 2]]));
    }

    /// An enum declared in a body has no closure: its values are built by
    /// functions registered under the variants' names. Code that names the
    /// enum brings the types its payloads name, as the closure of a record
    /// brings those of its fields, so a payload is built by its type's
    /// constructor with the body's variables wherever that code has gone:
    /// out of the body, into a record's field, onto a `pmap` worker, and
    /// when the payload's type is declared further down.
    #[test]
    fn pr409_r7_enum_declared_in_a_body_takes_its_payload_types_where_it_goes() {
        let escaped = r#"::t ns
f fn (k: Int): Any {
    P type { x: Int }
    P type fn (x: Int): P { P({x: add(x, k)}) }
    E enum { A(P), L(Vec<P>), O(P?), C }
    F enum { W(E), N }
    Q type { e: E, n: Int }
    one (v) { E.A(v).x }
    g fn (v: Int): Any { map(untype(E.L([v, add(v, 1)])).L, (p) { p.x }) }
    h (v) { F.W(E.O(v)).x }
    q (v) { Q({e: E.A(v), n: 1}).e.x }
    [one, g, h, q, E.A(3).x, pmap([1, 2], (i) { E.A(i).x })]
}
r f(10)
one r[0]
g r[1]
h r[2]
q r[3]
[one(3), g(1), h(2), q(4), r[4], r[5], pmap([1, 2], (i) { one(i) })]"#;
        assert_same_in_every_mode(escaped, &val!([13, [11, 12], 12, 14, 13, [11, 12], [11, 12]]));
        let declared_below = r#"::t ns
f fn (k: Int): Any {
    E enum { A(P), C }
    P type { x: Int }
    P type fn (x: Int): P { P({x: add(x, k)}) }
    (v) { E.A(v).x }
}
mk f(10)
[mk(3), pmap([1, 2], (i) { mk(i) })]"#;
        assert_same_in_every_mode(declared_below, &val!([13, [11, 12]]));
        let plain = r#"::t ns
f fn (k: Int): Any {
    P type { x: Int }
    E enum { A(P), B }
    mk (v) { E.A({x: add(v, k)}) }
    sz (e) {
        match e {
            E.A => { e.x }
            E.B => { 0 }
        }
    }
    [mk, sz]
}
r f(10)
mk r[0]
sz r[1]
[sz(mk(4)), map([1, 2], (i) { sz(mk(i)) })]"#;
        assert_same_in_every_mode(plain, &val!([14, [11, 12]]));
    }

    /// The value of a type declared in a body whose fields name a type
    /// with a constructor that reads the body is its closure, which holds
    /// that type: passed to `map` in the body, or called after the body
    /// returned it, it builds the field with that constructor.
    #[test]
    fn pr409_r7_local_type_passed_as_a_value_builds_its_fields() {
        let source = r#"::t ns
f fn (k: Int): Any {
    P type { x: Int }
    P type fn (x: Int): P { P({x: add(x, k)}) }
    Q type { p: P }
    [map([{p: 1}], Q), Q, P]
}
r f(10)
q r[1]
p r[2]
[first(r[0]).p.x, q({p: 2}).p.x, p(3).x, first(map([{p: 4}], q)).p.x]"#;
        assert_same_in_every_mode(source, &val!([11, 12, 13, 14]));
    }

    /// A function that captured a closure of its own body's record (a
    /// lambda that reaches a later declaration, in a variable, a Vec or a
    /// Map) still calls it after the body returned, from the body's VM and
    /// from a worker's, and what it hands on reaches the later declaration
    /// too. (The record holds such a member without the member holding the
    /// record: `bytecode::Family`.)
    #[test]
    fn pr409_r7_member_that_holds_a_closure_of_its_record_calls_it_anywhere() {
        let source = r#"::t ns
f fn (k: Int): Any {
    cb (x) { later(x) }
    wrap (x) { cb(add(x, 1)) }
    cbs [cb, wrap]
    tbl {a: cb, b: [wrap]}
    use fn (y) {
        c first(cbs)
        w tbl.b[0]
        [add(c(y), w(y)), cb, tbl.a]
    }
    pick fn () { use }
    later fn (z) { more(add(z, k)) }
    more fn (z) { mul(z, 2) }
    [use, pick, use(1)[0]]
}
r f(10)
use r[0]
pick r[1]
u2 pick()
out use(1)
cb out[1]
ta out[2]
[r[2], out[0], cb(2), ta(3), u2(3)[0], pmap([5, 6], (i) {
    c use(i)[1]
    c(i)
}), map([7], cb)]"#;
        assert_same_in_every_mode(source, &val!([46, 46, 24, 26, 54, [30, 32], [34]]));
    }

    /// A member that holds a closure a call made in the body returned,
    /// which holds the record of that call under the body's own, calls it
    /// wherever the member has gone, and a member of the call below calls
    /// a closure of the body. (The records hold such members without the
    /// members holding the records: `bytecode::Family`.)
    #[test]
    fn pr409_r8_member_that_holds_a_closure_of_a_call_below_calls_it_anywhere() {
        let source = r#"::t ns
f fn (k: Int): Any {
    cb (x) { later(x) }
    g fn (j: Int) {
        ia (x) { ib(x) }
        ib fn (x) { add(cb(x), j) }
        ia
    }
    h g(100)
    use fn (y) { add(h(y), cb(y)) }
    pick fn () { [use, h] }
    later fn (z) { add(z, k) }
    [use(1), use, pick, h]
}
r f(10)
use r[1]
pick r[2]
h r[3]
got pick()
u2 got[0]
h2 got[1]
[r[0], use(2), h(3), u2(4), h2(5), pmap([6, 7], (i) { use(i) }), map([8], h)]"#;
        assert_same_in_every_mode(source, &val!([122, 124, 113, 128, 115, [132, 134], [118]]));
    }

    /// A chain of closures, each of which captured the one before: built
    /// and called through all its levels, with and without a function the
    /// level declares after the closure that reaches it. (Copying a closure
    /// does not copy the chain it captured: `bytecode::ClosureEnv`.)
    #[test]
    fn a_long_chain_of_closures_that_capture_each_other_is_built_and_called() {
        let source = r#"::t ns
f fn (prev) { (x) { prev(add(x, 1)) } }
g fn (prev) {
    cb (x) { later(x) }
    later fn (z) { prev(add(z, 2)) }
    cb
}
top (x) { x }
go fn (n: Int, acc, step) { if(eq(n, 0), acc, go(sub(n, 1), step(acc), step)) }
plain go(100, top, f)
forward go(100, top, g)
[plain(0), forward(0)]"#;
        assert_same_in_every_mode(source, &val!([100, 200]));
    }

    /// Two calls that are not nested hold a closure of each other: the body
    /// hands a lambda that reaches a later declaration to a function, which
    /// keeps it in a declaration of its own and returns a lambda that
    /// reaches that one, and a later declaration of the body holds the
    /// result. Each calls the other wherever it has gone. (Their records
    /// are one group, freed together: `bytecode::Family`.)
    #[test]
    fn pr409_r9_calls_that_hold_each_others_closures_call_them_anywhere() {
        let source = r#"::t ns
q fn (c) {
    a (x) { b(x) }
    b fn (x) { add(c(x), 1000) }
    a
}
f fn (k: Int): Any {
    cb (x) { later(x) }
    h q(cb)
    use fn (y) { add(h(y), cb(y)) }
    pick fn () { [use, h] }
    later fn (z) { add(z, k) }
    [use(1), use, pick, h]
}
r f(10)
use r[1]
pick r[2]
h r[3]
got pick()
u2 got[0]
h2 got[1]
[r[0], use(2), h(3), u2(4), h2(5), pmap([6, 7], (i) { use(i) }), map([8], h),
 length(pmap(range(0, 40), (i) { f(i)[0] }))]"#;
        assert_same_in_every_mode(
            source,
            &val!([1022, 1024, 1013, 1028, 1015, [1032, 1034], [1018], 40]),
        );
    }

    /// The constructor of a variant of an enum declared in a body, named as
    /// a value (`map(xs, E.A)`, `E.A` bound, returned or held in a Vec),
    /// builds a payload whose type has a constructor that reads the body:
    /// in the body, out of it, on a worker, and in a closure written above
    /// the enum. Each call of the body has its own. A variant with a plain
    /// payload stays the function it is.
    #[test]
    fn pr409_r8_variant_constructor_of_a_body_enum_as_a_value_builds_its_payload() {
        let source = r#"::t ns
x-of fn (v: Any): Any { untype(v).A.x }
f fn (k: Int): Any {
    later (xs) { map(xs, G.A) }
    P type { x: Int }
    P type fn (x: Int): P { P({x: add(x, k)}) }
    E enum { A(P), B }
    F enum { W(E), N }
    G enum { A(P) }
    D enum { I(Int), B }
    wrap E.A
    {live: map([1, 2], E.A), out: E.A, bound: wrap(5), w: length(map([E.B], F.W)),
     par: pmap([7, 8], E.A), later: later, plain: map([9], D.I), all: [E.A]}
}
r f(10)
s f(100)
mk r.out
smk s.all[0]
later r.later
[map(r.live, x-of), x-of(mk(3)), map(map([4], mk), x-of), x-of(r.bound), r.w, map(r.par, x-of),
 map(later([1]), x-of), map(r.plain, (v) { untype(v).I }), x-of(smk(1))]"#;
        assert_same_in_every_mode(
            source,
            &val!([[11, 12], 13, [14], 15, 1, [17, 18], [11], [9], 101]),
        );
    }

    /// In a parallel block at the top of a namespace a binding reads the
    /// block's other names in any order, and a function declared there
    /// calls itself and reads them, as in a serial block: the program
    /// compiles, where each of these names was reported as unresolved.
    #[test]
    fn pr409_r6_top_level_parallel_block_names_resolve_in_any_order() {
        let source = r#"::t ns
k 10
r parallel {
    a sq(3)
    sq fn (n: Int): Int { add(mul(n, n), k) }
    count fn (i: Int, acc: Int): Int {
        if(eq(i, 0), acc, count(sub(i, 1), add(acc, 1)))
    }
    down fn (i: Int): Int {
        cond {
            eq(i, 0) => { base }
            => { down(sub(i, 1)) }
        }
    }
    base 7
    b count(2000, 0)
    c down(3)
}
[r.a, r.b, r.c, count(5, 0), down(1)]"#;
        assert_same_in_every_mode(source, &val!([19, 2000, 7, 5, 7]));
    }

    /// A branch of a parallel block runs after the functions and types of
    /// the block that its calls reach, and after what those read: through
    /// a function declared above the block, through a type's constructor,
    /// and through the type of a field. Each block gives what the same
    /// bindings give in a serial body.
    #[test]
    fn pr409_r6_parallel_branch_waits_for_the_declarations_its_calls_reach() {
        let through_functions = r#"::t ns
f fn (k: Int): Any {
    g fn (n: Int): Int { g2(n) }
    g2 fn (n: Int): Int { h(n) }
    r parallel {
        a map([1, 2], (i) { g(i) })
        h fn (n: Int): Int { j(add(n, base)) }
        j fn (n: Int): Int { add(n, off) }
        off mul(base, 2)
        base add(k, 100)
        b {m: g(5)}
        c is-err(g(1))
    }
    [r.a, r.b.m, r.c, g(3)]
}
twin fn (k: Int): Any {
    g fn (n: Int): Int { g2(n) }
    g2 fn (n: Int): Int { h(n) }
    base add(k, 100)
    off mul(base, 2)
    j fn (n: Int): Int { add(n, off) }
    h fn (n: Int): Int { j(add(n, base)) }
    a map([1, 2], (i) { g(i) })
    b {m: g(5)}
    c is-err(g(1))
    [a, b.m, c, g(3)]
}
[f(10), twin(10)]"#;
        let expected = val!([[331, 332], 335, false, 333]);
        assert_same_in_every_mode(through_functions, &val!([expected.clone(), expected]));
        let through_types = r#"::t ns
f fn (k: Int): Any {
    r parallel {
        a P(1).x
        b Q({p: 3, n: 1}).p.x
        Q type { p: P, n: Int }
        P type { x: Int }
        P type fn (x: Int): P { P({x: add(x, base)}) }
        base add(k, 100)
    }
    mk (v) { Q({p: v, n: 1}) }
    [r.a, r.b, P(3).x, mk(3).p.x, pmap([1, 2], (i) { Q({p: i, n: 1}).p.x }), mk]
}
o f(10)
mk o[5]
[o[0], o[1], o[2], o[3], o[4], mk(5).p.x]"#;
        assert_same_in_every_mode(through_types, &val!([111, 113, 113, 113, [111, 112], 115]));
        // A function above the block that reads a variable of the body is
        // not waiting for the block's binding of that name.
        let outer_variable = r#"::t ns
f fn (k: Int): Any {
    base 1
    g fn (n: Int): Int { add(n, base) }
    r parallel {
        base add(a, 100)
        a g(1)
    }
    [r.a, r.base]
}
f(10)"#;
        assert_same_in_every_mode(outer_variable, &val!([2, 102]));
    }

    /// A closure held in a Vec or Map that code handed to another VM holds
    /// is readied as one the code captured is: a `pmap` worker or a
    /// parallel branch calls it with the variables a call here would give
    /// it, and reaches a function the body declares after the hand-over.
    #[test]
    fn pr409_r6_closures_held_in_collections_are_readied_for_other_vms() {
        let template = r#"::t ns
f fn (xs: Vec): Any {
    k 1
    g fn (x: Int): Int { h(x) }
    fs [g]
    m {fns: {g: g}, held: [g]}
    k 10
    a MAP(xs, (i) {
        g2 first(fs)
        g2(i)
    })
    b MAP(xs, (i) { m.fns.g(i) })
    c MAP(xs, (i) { map(m.held, (q) { q(i) }) })
    h fn (x: Int): Int { add(x, k) }
    [slice(a, 0, 3), slice(b, 0, 3), slice(c, 0, 2)]
}
f(range(200))"#;
        let expected = val!([[10, 11, 12], [10, 11, 12], [[10], [11]]]);
        assert_same_in_every_mode(&template.replace("MAP", "map"), &expected);
        assert_same_in_every_mode(&template.replace("MAP", "pmap"), &expected);
        let later_variable = r#"::t ns
f fn (n: Int): Any {
    mk (d) { (x) { add(x, d, late) } }
    fs [mk(1), mk(2)]
    late 100
    r parallel {
        a map(fs, (g) { g(n) })
        b {
            g first(fs)
            g(n)
        }
        c add(n, 1)
    }
    [r.a, r.b, r.c]
}
f(1)"#;
        assert_same_in_every_mode(later_variable, &val!([[102, 103], 102, 2]));
    }

    #[test]
    fn pr409_direct_local_hof_loop_cache_respects_result_wrappers_and_namespaces() {
        let source = r#"::a ns
ns-val 40

make-mapper fn (k: Int): Fn {
    step fn (x): Any { [k, add(ns-val, 2), x] }
    step
}

::t ns
f fn (): Any {
    step ::a/make-mapper(7)
    foreign {"$type": "::hot::type/Result.Ok", "extra": 1}
    xs concat(map(range(70), (_i) { foreign }), [ok(ok(99))])
    out map(xs, step)
    [first(out), last(out)]
}
f()"#;
        assert_same_in_every_mode(
            source,
            &val!([
                [7, 42, {"$type": "::hot::type/Result.Ok", "extra": 1}],
                [7, 42, 99]
            ]),
        );
    }

    #[test]
    fn pr409_r5_closure_forward_between_bound_branch_and_mutual_chains() {
        let source = r#"::t ns
between fn (x: Int): Fn {
    a fn (): Int { b() }
    y add(x, 10)
    b fn (): Int { y }
    a
}
branch-escaped fn (k: Int): Fn {
    ignored cond {
        true => {
            m add(k, 1)
            h fn (): Int { m }
            h()
        }
        => { 0 }
    }
    () { h() }
}
mutual-direct fn (x: Int): Fn {
    a fn (n: Int): Int {
        cond {
            eq(n, 0) => { x }
            => {
                inner b()
                inner()
            }
        }
    }
    b fn (): Fn { () { a(0) } }
    a
}
anon-fn-escape fn (x: Int): Vec {
    g fn (go: Bool): Any {
        cond {
            go => { fn () { g(false) } }
            => { x }
        }
    }
    k [fn () { later() }]
    later fn (): Int { x }
    [g, k[0]]
}
forward-shadow fn (y: Int): Vec {
    l (y: Str) { b() }
    get-b fn (y: Str): Fn { b }
    c1 (y: Int) { b() }
    res1 c1(999)
    b fn (): Int { y }
    res2 step(1, 999)
    step fn (n: Int): Int { y }, (n: Int, y: Int): Int { step(n) }
    [l, get-b, res1, res2]
}
top-block {
    x 10
    f fn (): Int { x }
    call-f (x: Int) { f() }
    call-f(999)
}
all fn (): Vec {
    bw between(5)
    be branch-escaped(41)
    md mutual-direct(42)
    af anon-fn-escape(5)
    g3 af[0]
    k3 af[1]
    l3 g3(true)
    fs forward-shadow(5)
    l1 fs[0]
    gb fs[1]
    b2 gb("wrong")
    [bw(),
     be(),
     md(1),
     l3(),
     k3(),
     l1("wrong"),
     b2(),
     fs[2],
     fs[3],
     top-block]
}
all()
all()"#;
        assert_same_in_every_mode(source, &val!([15, 42, 42, 5, 5, 5, 5, 5, 5, 10]));
    }

    #[test]
    fn pr409_r5_moves_walks_all_overload_bodies_and_non_capturing_locals_dispatch() {
        let source = r#"::t ns
Temp type { deg: Int }
Int -> Temp fn (n: Int): Temp { Temp({deg: n}) }
moves-overload fn (): Vec {
    f fn (): Int { 0 }, (a: Int): Any { range }
    g f
    range [1, 2]
    pushed concat(range, [3])
    [pushed, g(1)]
}
local-dispatch fn (): Vec {
    read-temp fn (t: Temp): Int { t.deg }
    unbox fn match (x: Any): Int { Result.Ok(n) => { n } Result.Err(e) => { -1 } }
    call-f () { f(err("boom")) }
    f fn (): Int { 0 }, (r: Result): Bool { is-err(r) }
    g read-temp
    u unbox
    [g(3), u(err("boom")), call-f()]
}
all fn (): Vec {
    [moves-overload(), local-dispatch()]
}
all()
all()"#;
        assert_same_in_every_mode(source, &val!([[[1, 2, 3], [1, 2]], [3, -1, true]]));

        let arity_val = r#"::t ns
f fn (): Any {
    one fn (a: Any): Any { a }
    g one
    g(1, 2)
}
f()"#;
        let arity_spread = r#"::t ns
f fn (): Any {
    one fn (a: Any): Any { a }
    one(...["a", "b", "c"])
}
f()"#;
        for conf in [
            None,
            Some(crate::val!({"jit": {"threshold": 1}})),
            Some(crate::val!({"jit": {"mode": "disabled"}})),
        ] {
            let out1 = run_text(arity_val, conf.clone());
            assert!(
                out1.contains("expects 1 arguments, got 2") && !out1.contains('@'),
                "{out1}"
            );
            let out2 = run_text(arity_spread, conf);
            assert!(
                out2.contains("expects 1 arguments, got 3") && !out2.contains('@'),
                "{out2}"
            );
        }
    }

    #[test]
    fn pr409_r5_runtime_demangling_and_parallel_and_top_block_types() {
        let source = r#"::t ns
id fn (x: Any): Any { x }
top-checked {
    Pos type Int where gt(%, 0)
    [Pos(5), is-err(Pos(id(-1)))]
}
forward-where fn (n: Int): Vec {
    S type Int where small(%)
    y: Int where small(%) 4
    small fn (x: Int): Bool { lt(x, 10) }
    [S(n), is-err(S(id(20))), y]
}
value-does-not-shadow-type fn (): Vec {
    Pt type { n: Int }
    p Pt({n: 1})
    Pt 42
    q: Pt p
    Dir enum { Up, Down }
    go fn (Dir: Dir): Int {
        match Dir { Dir.Up => { 1 } Dir.Down => { 2 } }
    }
    lit: "say \"Pt\" now" | Pt p
    [q.n, Pt, go(Dir.Up), lit.n]
}
demangle-checks fn (): Vec {
    Email type "curtis@hot.dev" | "admin@hot.dev"
    e2 Email(id("wrong@hot.dev"))
    Pt type { x: Int }
    Row type { n: Int } where gt(%.n, 0)
    bad Pt({x: 1})
    e3 Row({n: id(bad)})
    p1: All<Map> parallel {
        sq fn (x: Int): Int { mul(x, x) }
        a sq(4)
    }
    p2 parallel {
        b {
            sq fn (x: Int): Int { add(x, 1) }
            sq(4)
        }
    }
    m2 err-value(e2).message
    m3 err-value(e3).message
    [contains(m2, "curtis@hot.dev"),
     and(contains(m3, "got Pt"), not(contains(m3, "@"))),
     is-fn(p1.sq),
     p1.a,
     p2.b]
}
all fn (): Vec {
    [top-checked, forward-where(3), value-does-not-shadow-type(), demangle-checks()]
}
all()
all()"#;
        assert_same_in_every_mode(
            source,
            &val!([
                [5, true],
                [3, true, 4],
                [1, 42, 1, 1],
                [true, true, true, 16, 5]
            ]),
        );

        let variant_arity = r#"::t ns
f fn (): Any {
    Kind enum { Small(Int) }
    g Kind.Small
    g(1, 2)
}
f()"#;
        let overload_err = r#"::t ns
id fn (x: Any): Any { x }
f fn (): Any {
    A type { a: Int }
    B type { b: Int }
    Pt type { x: Int }
    ov fn (x: A): Int { x.a }, (x: B): Int { x.b }
    ov(id(Pt({x: 1})))
}
f()"#;
        let consumed_err = r#"::t ns
f fn (): Any {
    take-int fn (n: Int): Int { n }
    g take-int
    g(err("boom"))
}
f()"#;
        for conf in [
            None,
            Some(crate::val!({"jit": {"threshold": 1}})),
            Some(crate::val!({"jit": {"mode": "disabled"}})),
        ] {
            let out_var = run_text(variant_arity, conf.clone());
            assert!(
                out_var.contains("Kind.Small") && !out_var.contains('@'),
                "{out_var}"
            );
            let out_ov = run_text(overload_err, conf.clone());
            assert!(
                out_ov.contains("No overload of `ov` with 1 parameter(s) accepts (Pt)")
                    && !out_ov.contains('@'),
                "{out_ov}"
            );
            let out_cons = run_text(consumed_err, conf);
            assert!(
                out_cons.contains("parameter `n`")
                    && out_cons.contains("take-int")
                    && !out_cons.contains('@'),
                "{out_cons}"
            );
        }
    }

    /// Aliases composed of a refinement keep their values plain, as the
    /// refinement does: `OptPos type Pos?` takes what `Pos` and `Null`
    /// take, and `PosVec type Vec<Pos>` checks its items. Its constructor
    /// tagged the value its check then gave back plain.
    #[test]
    fn aliases_of_constrained_types_build_their_values() {
        let source = r#"::t ns
Pos type Int where gt(%, 0)
OptPos type Pos?
PosVec type Vec<Pos>
id fn (x: Any): Any { x }
all fn (): Vec {
    [OptPos(id(5)), OptPos(id(null)), is-err(OptPos(id(-1))), is-err(OptPos(id("x"))),
     PosVec(id([1, 2])), is-err(PosVec(id([1, -2]))), is-type(PosVec(id([3])), PosVec)]
}
all()
all()"#;
        assert_same_with_and_without_jit(
            source,
            &val!([5, null, true, true, [1, 2], true, true]),
        );
    }

    /// An open literal union checks its `where` clause, as any alias does.
    #[test]
    fn an_open_literal_union_checks_its_where_clause() {
        let source = r#"::t ns
Code type open "a" | "b" where lt(length(%), 3)
id fn (x: Any): Any { x }
f fn (c: Code): Str { c }
all fn (): Vec { [f(id("a")), f(id("zz")), is-err(f(id("toolong"))), is-err(f(id(1)))] }
all()
all()"#;
        assert_same_with_and_without_jit(source, &val!(["a", "zz", true, true]));
    }

    /// A type declared in a function or lambda body is its own: it leaves
    /// the record info of the top-level type of its name alone, so updates
    /// of that type's values still check its fields; and a local type over
    /// a built-in one keeps its default constructor for its base beside its
    /// custom ones.
    #[test]
    fn local_types_keep_to_their_bodies() {
        let source = r#"::t ns
Rec type { a: Int }
mk fn (): Rec { Rec({a: 1}) }
upd fn (r: Rec, v: Any): Any {
    r.a v
    r
}
local fn (): Any {
    Rec type { b: Str }
    Rec({b: "x"}).b
}
lam fn (): Any {
    f (x) {
        Rec type { c: Str }
        Rec({c: x}).c
    }
    f("y")
}
labels fn (): Vec {
    Lbl type Str
    fn (n: Int): Lbl { Lbl(`n${n}`) }
    [Lbl("a"), Lbl(5)]
}
all fn (): Vec {
    [local(), lam(), is-err(upd(mk(), "str")), upd(mk(), 2).a, labels()]
}
all()
all()"#;
        assert_same_with_and_without_jit(
            source,
            &val!([
                "x",
                "y",
                true,
                2,
                [{"$type": "::t/Lbl@labels", "$val": "a"}, {"$type": "::t/Lbl@labels", "$val": "n5"}]
            ]),
        );
    }

    /// A type declared in a block of a `parallel` branch is local to the
    /// function body too: it leaves the record info of the top-level type
    /// of its name alone, so updates of that type's values still check and
    /// keep it.
    #[test]
    fn local_types_in_parallel_branches_keep_to_their_bodies() {
        let source = r#"::t ns
Pt type { x: Int }
id fn (x: Any): Any { x }
branch fn (): Any {
    r parallel {
        a serial {
            Pt type Str
            Pt("s")
        }
        b 1
    }
    r.b
}
all fn (): Vec {
    p Pt(id({x: 1}))
    [branch(), merge(p, {x: 2}), is-err(assoc(p, "x", "bad"))]
}
all()
all()"#;
        assert_same_with_and_without_jit(
            source,
            &val!([1, {"$type": "::t/Pt", "$val": {"x": 2}}, true]),
        );
    }

    /// A type declared in a function body under the name of a constrained
    /// top-level type is built by its own declaration, not by that type's
    /// check: the local record below was rejected as no `Int`.
    #[test]
    fn a_local_type_is_built_by_its_own_declaration() {
        let source = r#"::t ns
Pos type Int where gt(%, 0)
Dir enum { Up, Down(Int) } where not(eq(%, Dir.Down(0)))
f fn (): Any {
    Pos type { x: Int }
    Dir enum { Left(Int), Right }
    [Pos({x: 1}), Dir.Left(2)]
}
f()"#;
        assert_eq!(
            compile_and_run(source),
            Ok(val!([
                {"$type": "::t/Pos@f", "$val": {"x": 1}},
                {"$type": "::t/Dir@f.Left", "$val": 2}
            ]))
        );
    }

    /// A function declared in a function body is visible in that body
    /// alone: it never replaces a namespace function of its name, a core
    /// function, or another body's function of its name, whatever runs
    /// first. In its body it is visible after its block, before its
    /// declaration (mutual recursion), in lambdas and nested local
    /// functions, as a value, through pipes and spreads.
    #[test]
    fn local_functions_keep_to_their_functions() {
        let source = r#"::t ns
sq fn (x: Int): Int { mul(x, x) }
f fn (): Int {
    sq fn (x: Int): Int { add(x, 1000) }
    sq(1)
}
g fn (): Int {
    sq fn (x: Int): Int { add(x, 2000) }
    sq(1)
}
h fn (): Any {
    length fn (x: Any): Str { "mine" }
    length("abc")
}
uses-length fn (): Int { length("abc") }
k fn (n: Int): Any {
    v serial {
        ev fn (m: Int): Bool { if(eq(m, 0), true, od(sub(m, 1))) }
        od fn (m: Int): Bool { if(eq(m, 0), false, ev(sub(m, 1))) }
        1
    }
    go fn (m: Int): Int { if(eq(m, 0), n, go(sub(m, 1))) }
    twice fn (x: Int): Int {
        inc fn (y: Int): Int { add(y, n) }
        inc(inc(x))
    }
    pick fn (c: Bool, lazy a: Any, lazy b: Any): Any { if(c, do(a), do(b)) }
    [ev(4), od(4), map([1, 2], (x) { go(x) }), map([1, 2], sq), map([1, 2], go),
     [1, 2] |> map(twice), go(...[3]), pick(true, go(2), fail("no")), v]
}
all fn (): Any {
    [sq(3), f(), g(), sq(3), h(), uses-length(), k(5), sq(3)]
}
[all(), sq(4)]"#;
        assert_same_in_every_mode(
            source,
            &val!([
                [9, 1001, 2001, 9, "mine", 3,
                 [true, false, [5, 5], [1, 4], [5, 5], [11, 12], 5, 5, 1], 9],
                16
            ]),
        );
    }

    /// A function declared in a body reads that body's variables as they
    /// were at its declaration, whoever calls it. A call by name ran the
    /// function registered under the name, which read them from whatever
    /// was running: a block's variable, a lambda's parameter or a sibling's
    /// parameter of the same name stood in (`k 99`, `(k) { .. }`, `h`'s
    /// `y`), a later binding of the name replaced the one it was declared
    /// under, and a parallel branch found none.
    #[test]
    fn a_local_function_reads_the_variables_it_was_declared_with() {
        let source = r#"::t ns
f fn (y: Int): Any {
    k 10
    sq fn (x: Int): Int { add(add(x, y), k) }
    t fn (a: Int): Int { add(a, y) }, (a: Int, b: Int): Int { add(t(a), b) },
      (a: Str): Str { `${a}${y}` }
    go fn (i: Int, acc: Int): Int { if(eq(i, 0), acc, go(sub(i, 1), add(acc, y))) }
    in-block cond { true => { k 99
        sq(0) } => { 0 } }
    in-lambda [1, 2] |> map((k) { sq(k) })
    h fn (y: Int): Int { sq(0) }
    p parallel {
        a sq(1)
        b sq(2)
    }
    before [sq(0), in-block, in-lambda, h(100), 5 |> sq(), sq(...[3]),
            first(map([100], (y) { [t(1), t(1, 2), t("s"), go(y, 0)] })), p,
            if(gt(y, 0), sq(4), 0)]
    y 7
    [before, sq(0), map([0], sq)]
}
f(1)"#;
        assert_same_in_every_mode(
            source,
            &val!([
                [11, 11, [12, 13], 11, 16, 14, [2, 4, "s1", 100], {"a": 12, "b": 13}, 15],
                11,
                [11]
            ]),
        );
    }

    /// A function declared in a body still has that body's variables once
    /// the body has returned: called by a lambda the body returned, by a
    /// sibling declared above or below it, by itself from a lambda, and
    /// through the function registered under its name where its closure is
    /// out of reach. Each of the first three failed with "Variable 'y' not
    /// found".
    #[test]
    fn a_local_function_outlives_the_call_that_declared_it() {
        let source = r#"::t ns
through-lambda fn (y: Int): Any {
    k 10
    sq fn (x: Int): Int { add(add(x, y), k) }
    (x) { sq(x) }
}
sibling-above fn (y: Int): Any {
    a fn (x: Int): Int { add(x, y) }
    b fn (x: Int): Int { mul(a(x), 2) }
    b
}
sibling-below fn (limit: Int, z: Int): Any {
    walk fn (n: Int): Int { step(n) }
    step fn (n: Int): Int { if(gt(n, limit), tail(n), walk(add(n, 1))) }
    tail fn (n: Int): Int { add(n, z) }
    walk
}
each-other fn (y: Int, z: Int): Any {
    even fn (n: Int): Any { if(eq(n, 0), ["e", y], odd(sub(n, 1))) }
    odd fn (n: Int): Any { if(eq(n, 0), ["o", z], even(sub(n, 1))) }
    {e: even, o: odd}
}
itself fn (y: Int): Any {
    walk fn (n: Int): Vec {
        if(eq(n, 0), [y], concat([n], first(map([sub(n, 1)], (m) { walk(m) }))))
    }
    walk
}
a through-lambda(1)
b sibling-above(5)
c sibling-below(3, 100)
d each-other(1, 2)
e itself(9)
even d.e
odd d.o
[a(1), map([1, 2], a), b(1), map([1, 2], b), c(0), map([0, 9], c),
 even(3), even(4), odd(3), odd(4), e(2)]"#;
        assert_same_in_every_mode(
            source,
            &val!([
                12, [12, 13], 12, [12, 14], 104, [104, 109],
                ["o", 2], ["e", 1], ["e", 1], ["o", 2], [2, 1, 9]
            ]),
        );
    }

    /// A spread call reaches a lambda held in a local in compiled code too.
    /// The compiled call looked the local's name up as a function's and
    /// found none.
    #[test]
    fn a_spread_call_reaches_a_local_lambda_in_every_mode() {
        let source = r#"::t ns
g (x) { add(x, 2) }
f fn (): Any {
    args [3]
    k (x) { add(x, 3) }
    [g(...args), k(...args)]
}
f()"#;
        assert_same_in_every_mode(source, &val!([5, 6]));
    }

    /// A function declared in a body with several signatures takes all of
    /// them, by arity and by type, as a namespace function does, and so
    /// does its value: returned, passed to `map` or kept in a Map. A
    /// variadic one gathers its rest arguments through its value too.
    #[test]
    fn a_local_function_takes_every_signature() {
        let source = r#"::t ns
P type { a: Int }
Q type { b: Int }
f fn (k: Str): Any {
    two fn (a: Str): Str { `one:${a}${k}` }, (a: Str, b: Str): Str { `two:${a}${b}${k}` }
    ty fn (x: Int): Str { `int${k}` }, (x: Str): Str { `str${k}` }
    pq fn (x: P): Str { "P" }, (x: Q): Str { "Q" }
    va fn (a: Int, ...r): Any { [a, r, k] }
    m {t: two, y: ty}
    [two("a"), two("a", "b"), ty(1), ty("s"), pq(Q({b: 1})), map(["x"], two),
     map([1, "b"], ty), map([P({a: 1}), Q({b: 1})], pq), va(1, 2, 3), map([5], va),
     m.t("q", "r"), m.y(2), two]
}
r f("!")
t last(r)
concat(butlast(r), [t("z"), t("y", "w")])"#;
        assert_same_in_every_mode(
            source,
            &val!([
                "one:a!", "two:ab!", "int!", "str!", "Q", ["one:x!"], ["int!", "str!"],
                ["P", "Q"], [1, [2, 3], "!"], [[5, [], "!"]], "two:qr!", "int!", "one:z!",
                "two:yw!"
            ]),
        );
    }

    /// A call of a local function's value that no signature takes fails as
    /// a call of a namespace function's value does.
    #[test]
    fn a_local_function_value_fails_as_a_namespace_functions_does() {
        assert_fails_in_every_mode(
            r#"::t ns
f fn (): Any { two fn (a: Str): Str { a }, (a: Str, b: Str): Str { b }
    two }
t f()
t("a", "b", "c")"#,
            "expects 1 or 2 arguments, got 3",
        );
        assert_fails_in_every_mode(
            r#"::t ns
P type { a: Int }
Q type { b: Int }
f fn (): Any { pq fn (x: P): Str { "P" }, (x: Q): Str { "Q" }
    pq }
t f()
t(5)"#,
            "No overload of `pq` with 1 parameter(s) accepts (Int)",
        );
    }

    /// A type declared in a function body is a type of its own: a namespace
    /// type of its name, or another body's, is another type, before and
    /// after the body runs, and its values carry its own tag.
    #[test]
    fn local_types_are_types_of_their_own() {
        let source = r#"::t ns
Pt type { x: Int }
as-any fn (x: Any): Any { x }
f fn (): Any {
    Pt type Str
    Pt("local")
}
g fn (): Any {
    Pt type { y: Str }
    Pt({y: "q"})
}
h fn (): Any {
    T type { a: Int }
    T type { b: Str }
    E enum { A(Int), B }
    [T({b: "x"}), E.A(3), E.B]
}
x fn (p: Pt): Int { p.x }
all fn (): Any {
    [f(), is-err(Pt(as-any("zz"))), Pt({x: 1}), g(), is-type(g(), Pt), x(Pt({x: 3})), h()]
}
[all(), is-err(Pt(as-any("zz")))]"#;
        assert_same_in_every_mode(
            source,
            &val!([
                [
                    {"$type": "::t/Pt@f", "$val": "local"},
                    true,
                    {"$type": "::t/Pt", "$val": {"x": 1}},
                    {"$type": "::t/Pt@g", "$val": {"y": "q"}},
                    false,
                    3,
                    [
                        {"$type": "::t/T#2@h", "$val": {"b": "x"}},
                        {"$type": "::t/E@h.A", "$val": 3},
                        {"$type": "::t/E@h.B"}
                    ]
                ],
                true
            ]),
        );
    }

    /// A type over another namespace's type builds what that one holds as
    /// it's declared there: `Circle` below names a record in `::a`, not the
    /// literal union of `::b`.
    #[test]
    fn a_type_over_another_namespaces_type_builds_its_contents_there() {
        let source = r#"::a ns
Circle type { r: Int }
Circles type Vec<Circle>

::b ns
Circle type "x" | "y"
Wrap type ::a/Circles
Wrap([{r: 1}])"#;
        assert_eq!(
            same_in_every_jit_mode(source),
            Ok(val!({
                "$type": "::b/Wrap",
                "$val": [{"$type": "::a/Circle", "$val": {"r": 1}}]
            }))
        );
    }

    /// A local function's call to itself checks the local's own parameter
    /// types, not those of a top-level function of its name.
    #[test]
    fn a_local_function_calling_itself_checks_its_own_parameters() {
        let source = r#"::t ns
Pos type Int where gt(%, 0)
Small type Int where lt(%, 10)
foo fn (a: Pos, b: Pos): Int { 0 }
main fn (): Any {
    foo fn (a: Pos, b: Small): Int {
        if(eq(b, 50), b, if(is-err(foo(a, a)), -1, 7))
    }
    call(foo, [50, 1])
}
main()"#;
        assert_same_with_and_without_jit(source, &val!(-1));
    }

    /// A lambda reads names in the frames it was created in, and so does a
    /// local function it calls. Compiled code used a lambda that captures
    /// nothing as a constant, with no link to those frames, so the local
    /// function read the frames of whoever called the lambda: `helper`
    /// below found `coll` in hot-std's `map`, whose own parameter has that
    /// name, and returned 1. Each shape runs interpreted, compiled, and
    /// compiled without pipeline fusion.
    #[test]
    fn a_lambda_made_by_compiled_code_reads_the_frames_it_was_made_in() {
        let src = r#"::t ns
through-map fn (coll) {
    helper fn (x) { length(coll) }
    map([1], (x) { helper(x) })
}
reads-a-local fn (n) {
    base [n, n, n]
    helper fn (x) { add(x, length(base)) }
    map([1, 2], (x) { helper(x) })
}
two-deep fn (coll) {
    helper fn (x) { length(coll) }
    map([1], (x) { map([x], (y) { helper(y) }) })
}
through-reduce fn (coll, initial) {
    helper fn (x) { add(length(coll), initial) }
    reduce([1, 2], (acc, x) { add(acc, helper(x)) }, 0)
}
through-filter fn (coll, predicate) {
    keep fn (x) { lt(x, add(length(coll), predicate)) }
    filter([0, 1, 2, 3, 4], (x) { keep(x) })
}
a-pipeline fn (coll) {
    helper fn (x) { add(x, length(coll)) }
    [1, 2, 3] |> map((x) { helper(x) }) |> filter((x) { gt(helper(x), 6) })
}
passed-itself fn (coll) {
    helper fn (x) { length(coll) }
    map([1], helper)
}
uncaptured-local fn (n) {
    xs [n]
    late () { [...xs, 3] }
    [late(), map([0], (x) { late() })]
}
run fn () {
    [
        through-map([1, 2]),
        reads-a-local(7),
        two-deep([1, 2, 3]),
        through-reduce([1, 2], 10),
        through-filter([1, 2], 1),
        a-pipeline([1, 2]),
        passed-itself([1, 2]),
        uncaptured-local(9),
    ]
}
run()
run()"#;
        let expected = val!([
            [2],
            [4, 5],
            [[3]],
            24,
            [0, 1, 2],
            [5],
            [2],
            [[9, 3], [[9, 3]]]
        ]);
        for conf in [
            Some(val!({"jit": {"mode": "off"}})),
            Some(val!({"jit": {"threshold": 1}})),
            Some(val!({"jit": {"threshold": 1, "hof": {"fusion": false}}})),
        ] {
            let label = format!("{conf:?}");
            let out = compile_and_run_with_std_conf(src, conf)
                .unwrap_or_else(|e| panic!("{label} run failed: {e}"));
            assert_eq!(out, expected, "{label}");
        }
    }

    fn strs(values: &[&str]) -> Val {
        Val::vec(values.iter().map(|s| Val::from(*s)).collect())
    }

    /// A value imported from another namespace evaluates in its home
    /// namespace: its initializer finds that namespace's types, functions,
    /// and aliases, which the importer need not have.
    #[test]
    fn imported_value_evaluates_in_its_home_namespace() {
        let src = r#"::mp::duty ns
s4 ::mp::text/s4
s4-title ::mp::text/s4-title
s4-loud ::mp::text/s4-loud
shape ::mp::text/shape
heading ::mp::text/heading-of-s4()
probe fn (): Vec {
    [s4.section, s4-title, s4-loud, shape.section, heading]
}

::mp::text ns
::fmt ::mp::fmt
Clause type { section: Str, heading: Str, text: Str }
Shape enum { Circle(Clause), Dot }
title fn (c: Clause): Str { `${c.section} ${c.heading}` }
s4 Clause(section: "§4", heading: "Reporting", text: "Log it.")
s4-title title(s4)
s4-loud ::fmt/loud(s4.heading)
shape Shape.Circle({section: "§5", heading: "Holds", text: "Hold it."})
heading-of-s4 fn (): Str { s4.heading }

::mp::fmt ns
loud fn (s: Str): Str { uppercase(s) }

::mp::main ns
::mp::duty/probe()
::mp::duty/probe()"#;
        assert_same_with_and_without_jit(
            src,
            &strs(&["§4", "§4 Reporting", "REPORTING", "§5", "Reporting"]),
        );
        assert_eq!(
            compile_and_run_with_std_ast(src).as_ref(),
            Ok(&strs(&["§4", "§4 Reporting", "REPORTING", "§5", "Reporting"])),
        );
    }

    /// Namespaces that read each other's values run in source order, so the
    /// first reads a value its partner has not stored yet. The VM then
    /// evaluates that value's initializer from the AST, in its home
    /// namespace.
    #[test]
    fn value_read_before_its_namespace_runs_evaluates_in_its_home_namespace() {
        let src = r#"::mp::a ns
z "from a"
x ::mp::b/y

::mp::b ns
Note type { text: Str }
y Note(text: "from b")
w ::mp::a/z

::mp::c ns
probe fn (): Vec {
    x ::mp::a/x
    [x.text, ::mp::b/w]
}
probe()"#;
        assert_eq!(
            compile_and_run_with_std_ast(src).as_ref(),
            Ok(&strs(&["from b", "from a"])),
        );
    }

    /// A value can call a function before the function's namespace has run.
    /// The type aliases that function names are bound by then, so the run
    /// doesn't depend on which namespace sorts first.
    #[test]
    fn value_calling_a_function_finds_its_type_aliases() {
        let src = r#"::aa::c ns
made ::o::b/make()

::o::b ns
Thing ::o::a/Thing
make fn (): Thing { Thing(n: 1) }

::o::a ns
Thing type { n: Int }

::main ns
::aa::c/made.n"#;
        assert_same_with_and_without_jit(src, &Val::Int(1));
    }

    /// The initializer evaluated for a namespace that hasn't run reads the
    /// variables that namespace has bound, and none of the reader's: not even
    /// one the reader has read for the last time.
    #[test]
    fn a_value_read_before_it_is_bound_sees_none_of_the_readers_variables() {
        let src = r#"::zz ns
go fn (k: Int): Vec {
    q {p: concat([5], [k]), n: 2}
    r [k]
    i 1
    b concat(q.p, [3])
    c concat(r, [k])
    [b, c, ::aa/parts, ::aa/whole, ::aa/picked, ::aa/called, q.n, i]
}

::aa ns
bump fn (x: Int): Int { mul(x, 100) }
q {p: [8], n: 4}
r [9]
i 0
res ::zz/go(6)
parts [q.p, q.n]
whole concat(r, [1])
picked q.p[i]
called bump(3)

::t ns
::aa/res"#;
        let expected = val!([[5, 6, 3], [6, 6], [[8], 4], [9, 1], 8, 300, 2, 1]);
        for conf in [
            None,
            Some(val!({"jit": {"threshold": 1}})),
            Some(val!({"jit": {"mode": "disabled"}})),
        ] {
            let result = run_with_std(src, conf.clone(), false, true);
            assert_eq!(result.as_ref(), Ok(&expected), "{conf:?}");
        }
    }

    /// Such an initializer that reads what its namespace hasn't bound yet
    /// fails for it, whether or not the reader has a variable of that name.
    /// Evaluating the other initializer too would give some of these a wrong
    /// value, and run a call twice.
    #[test]
    fn a_value_read_before_what_it_reads_is_bound_fails() {
        let locals = "a {p: [k0]}\n k k0\n ty {v: [k0]}\n met k0\n id k0\n";
        for (read, missing) in [
            ("parts", "a"),
            ("spr", "k"),
            ("of-ty", "ty"),
            ("of-met", "met"),
            ("pair", "id"),
        ] {
            for locals in ["", locals] {
                let src = format!(
                    r#"::zz ns
go fn (k0: Int): Any {{
 {locals} x ::aa/{read}
 [x]
}}
ten 10
res go(6)

::aa ns
from-zz ::zz/ten
Tt type {{ v: Vec }}
do-id fn (): Int {{ add(1, 2) }}
a {{p: [7]}}
k 2
parts [a.p, k]
spr [...a.p, k]
ty Tt({{v: a.p}})
of-ty [ty.v, k]
met meta {{v: [7, k]}} 5
of-met [::hot::meta/get(met), k]
id do-id()
pair [id, id]

::t ns
::zz/res"#
                );
                for conf in [
                    None,
                    Some(val!({"jit": {"threshold": 1}})),
                    Some(val!({"jit": {"mode": "disabled"}})),
                ] {
                    let error = run_with_std(&src, conf.clone(), false, true)
                        .expect_err("reads what isn't bound");
                    assert!(
                        error.contains(&format!("Variable '{missing}' not found")),
                        "{read} under {conf:?}: {error}"
                    );
                }
            }
        }
    }

    /// `{...a, items: f(a.items)}` of what isn't a map fails for that, before
    /// `f` runs.
    #[test]
    fn a_spread_fails_before_the_entries_after_it_run() {
        for (source, expected) in [
            ("5", "MergeMaps requires two maps, got: Map({}) and Int(5)"),
            ("null", "MergeMaps requires two maps, got: Map({}) and Null"),
            ("[1]", "MergeMaps requires two maps, got: Map({}) and Vec([Int(1)])"),
            ("{items: 1}", "entry"),
        ] {
            assert_fails_in_every_mode(
                &format!(
                    "::t ns\nf fn (a: Any): Any {{ {{...a, items: [fail(\"entry\"), a.items]}} }}\nf({source})"
                ),
                expected,
            );
        }
    }

    /// Every name for a type or variant is there before any namespace runs.
    /// These namespaces read each other's values, so no order would help:
    /// `::aa::c` runs first, and calls into `::o::b` before it has run. Each
    /// alias gets its own program, since a local alias is a value that would
    /// otherwise move `::o::b` first for the aliases beside it.
    #[test]
    fn type_aliases_are_bound_before_any_namespace_runs() {
        let cases = [
            ("record", "Thing ::o::a/Thing", "Thing(n: 1).n", val!(1)),
            ("enum", "Dir ::o::a/Dir", "eq(Dir.Up, ::o::a/Dir.Up)", val!(true)),
            (
                "record variant",
                "Round ::o::a/Shape.Circle",
                "Round(r: 2).r",
                val!(2),
            ),
            (
                "plain variant",
                "Pack ::o::a/Shape.Boxed",
                r#"eq(Pack("x"), ::o::a/Shape.Boxed("x"))"#,
                val!(true),
            ),
            (
                "unit variant",
                "Spot ::o::a/Shape.Dot",
                "eq(Spot, ::o::a/Shape.Dot)",
                val!(true),
            ),
            ("where type", "Port ::o::a/Port", "Port(80)", val!(80)),
            (
                "literal union",
                "Fruit ::o::a/Fruit",
                r#"Fruit("apple")"#,
                val!("apple"),
            ),
            (
                "alias of an alias",
                "Relayed ::o::d/Thing",
                "Relayed(n: 3).n",
                val!(3),
            ),
            (
                "local alias",
                "Thing ::o::a/Thing\nNear Thing",
                "Near({n: 4}).n",
                val!(4),
            ),
            (
                "alias of a local alias",
                "Thing ::o::a/Thing\nNear Thing\nNearer Near",
                "Nearer({n: 5}).n",
                val!(5),
            ),
            (
                "local variant",
                "Dir ::o::a/Dir\nDown Dir.Down",
                "eq(Down, ::o::a/Dir.Down)",
                val!(true),
            ),
        ];
        let mut failures = Vec::new();
        for (kind, aliases, expression, expected) in &cases {
            let src = format!(
                r#"::aa::c ns
base 5
made ::o::b/make()

::o::b ns
{aliases}
limit ::aa::c/base
make fn (): Any {{ {expression} }}

::o::d ns
Thing ::o::a/Thing

::o::a ns
Thing type {{ n: Int }}
Dir enum {{ Up, Down }}
Circle type {{ r: Int }}
Shape enum {{ Circle(Circle), Boxed(Str), Dot }}
Port type Int where between(%, 1, 65535)
Fruit type "apple" | "banana"

::main ns
::aa::c/made"#
            );
            for conf in [None, Some(val!({"jit": {"threshold": 1}}))] {
                let got = compile_and_run_with_std_conf(&src, conf);
                if got.as_ref() != Ok(expected) {
                    failures.push(format!("{kind}: {got:?}"));
                }
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    /// A value whose Map or Vec literal calls into another namespace waits
    /// for that namespace to run, so the callee finds its own constants.
    /// Calls held inside a literal were invisible to the ordering, and the
    /// importer (first in source order) ran before `CONST` was stored.
    #[test]
    fn value_calling_another_namespace_inside_a_literal_runs_after_it() {
        let src = r#"::rdoc::a ns
VALUE {name: ::zz::b/get-name().name}
NAMES [::zz::b/get-name().name, "y"]
SPREAD {...::zz::b/get-name(), extra: ::zz::b/get-name().name}

::zz::b ns
CONST "x"
get-name fn (): Map { {name: CONST} }

::main ns
names ::rdoc::a/NAMES
[::rdoc::a/VALUE.name, names[0], ::rdoc::a/SPREAD.extra]"#;
        assert_same_with_and_without_jit(src, &strs(&["x", "x", "x"]));
    }

    /// An Err passed to a parameter not declared `Result` halts by design
    /// (the Result-boundary rule); the halt names that parameter and
    /// function, since the Err may have been made far from the call.
    #[test]
    fn consumed_err_argument_halt_names_parameter_and_function() {
        let src = r#"::t ns
takes fn (x: Int): Int { add(x, 1) }
probe fn (s: Str): Int {
    n Int(s)
    takes(n)
}
probe("1")
probe("2")
probe("3")
probe("abc")"#;
        for (mode, conf) in [
            ("jit", crate::val!({"jit": {"threshold": 1}})),
            ("interpreter", crate::val!({"jit": {"mode": "off"}})),
        ] {
            let error = compile_and_run_with_std_conf(src, Some(conf))
                .expect_err("an Err passed to an Int parameter halts");
            assert!(
                error.contains(
                    "Result error: Cannot convert 'abc' to Int (an Err passed to parameter `x` of ::t/takes; declare the parameter `Result` to receive Errs)"
                ),
                "{mode}: {error}"
            );
        }
    }

    /// `in` and `update` are natives, and halt as `some(coll, eq(%, value))`
    /// and `assoc(map, key, func(get(map, key)))` do.
    #[test]
    fn in_and_update_halts_name_what_consumed_the_err() {
        let cases = [
            (
                r#"in(1, [2, err("boom"), 1])"#,
                "boom (an Err passed to placeholder `%` of a lambda;",
            ),
            (
                r#"in(err("boom"), [])"#,
                "boom (an Err passed as argument 1 of ::hot::cmp/in, which needs a value;",
            ),
            (
                r#"update({a: 1}, "a", (n) { err("boom") })"#,
                "boom (an Err passed to parameter `value` of ::hot::coll/assoc;",
            ),
            (
                r#"update({a: "x"}, "a", Int)"#,
                "Cannot convert 'x' to Int (an Err passed to parameter `value` of ::hot::coll/assoc;",
            ),
            (
                r#"update({a: err("boom")}, "a", (n) { n })"#,
                "boom (an Err passed to parameter `n` of a lambda;",
            ),
            (
                r#"update({a: 1}, {"$type": "::hot::type/Result.Ok", "$val": err("boom")}, (n) { n })"#,
                "boom (an Err passed to parameter `key` of ::hot::coll/get;",
            ),
            (
                r#"update(err("boom"), "a", (n) { n })"#,
                "boom (an Err passed as argument 1 of ::hot::coll/update, which needs a value;",
            ),
        ];
        for (call, expected) in cases {
            let src = format!("::t ns\nprobe fn (): Any {{ {call} }}\nprobe()");
            for conf in [
                None,
                Some(crate::val!({"jit": {"threshold": 1}})),
                Some(crate::val!({"jit": {"mode": "off"}})),
            ] {
                let error = compile_and_run_with_std_conf(&src, conf.clone())
                    .expect_err("the Err is consumed");
                assert!(
                    error.contains(&format!("Result error: {expected}")),
                    "{conf:?}: {error}\n{src}"
                );
            }
        }
    }

    /// Lambdas, placeholder lambdas and natives consume an Err as user
    /// functions do, and each halt names what consumed it.
    #[test]
    fn consumed_err_halt_names_lambda_placeholder_and_native() {
        let cases = [
            (
                "probe fn (): Any { f (x) { 1 }\n f(err(\"boom\")) }",
                "boom (an Err passed to parameter `x` of a lambda;",
            ),
            (
                "probe fn (): Any { map([err(\"boom\")], add(%, 1)) }",
                "boom (an Err passed to placeholder `%` of a lambda;",
            ),
            (
                "probe fn (): Any { is-null(err(\"boom\")) }",
                "boom (an Err passed as argument 1 of ::hot::type/is-null, which needs a value;",
            ),
            (
                "probe fn (n: Int): Any { add(n, err(\"boom\")) }",
                "boom (an Err passed as argument 2 of ::hot::math/add, which needs a value;",
            ),
            (
                "probe fn (): Any { length(err(\"boom\")) }",
                "boom (an Err passed as argument 1 of ::hot::coll/length, which needs a value;",
            ),
        ];
        for (body, expected) in cases {
            let call = if body.contains("(n: Int)") { "probe(1)" } else { "probe()" };
            let src = format!("::t ns\n{body}\n{call}");
            for (mode, conf) in [
                ("jit", crate::val!({"jit": {"threshold": 1}})),
                ("interpreter", crate::val!({"jit": {"mode": "off"}})),
            ] {
                let error = compile_and_run_with_std_conf(&src, Some(conf))
                    .expect_err("the Err is consumed");
                assert!(
                    error.contains(&format!("Result error: {expected}")),
                    "{mode}: {error}\n{src}"
                );
            }
        }
    }

    /// Compiled code halts on a numeric op's Err at the op when every path
    /// consumes it, so it has to name the consumer the interpreter names.
    #[test]
    fn numeric_err_consumed_in_compiled_code_names_its_consumer() {
        let cases = [
            (
                "takes fn (x: Int): Int { x }\nprobe fn (n: Int): Int { takes(add(n, 9223372036854775807)) }",
                "Integer overflow (an Err passed to parameter `x` of ::t/takes;",
            ),
            (
                "probe fn (n: Int): Int { mul(add(n, 9223372036854775807), 2) }",
                "Integer overflow (an Err passed as argument 1 of ::hot::math/mul, which needs a value;",
            ),
        ];
        for (body, expected) in cases {
            let src = format!("::t ns\n{body}\nprobe(0)\nprobe(0)\nprobe(1)");
            for (mode, conf) in [
                ("jit", crate::val!({"jit": {"threshold": 1}})),
                ("interpreter", crate::val!({"jit": {"mode": "off"}})),
            ] {
                let error = compile_and_run_with_std_conf(&src, Some(conf))
                    .expect_err("the overflow is consumed");
                assert!(
                    error.contains(&format!("Result error: {expected}")),
                    "{mode}: {error}\n{src}"
                );
            }
        }
    }

    /// A value of a declared type over a number compares as the number it
    /// holds, in both tiers, for `Dec` and `Int` alike. Compared any other way,
    /// 80 comes out above 100 and 200 below 80.
    #[test]
    fn named_numbers_compare_as_the_numbers_they_hold() {
        let mut cases = Vec::new();
        for (low, high) in [("Money(80.0)", "Money(200.0)"), ("Count(80)", "Count(200)")] {
            cases.extend([
                (format!("gt-any({low}, 100)"), false),
                (format!("lt-any({low}, 100)"), true),
                (format!("gte-any({low}, 100)"), false),
                (format!("lte-any({low}, 100)"), true),
                (format!("gt-any({high}, 100)"), true),
                (format!("lt-any({high}, 100)"), false),
                (format!("gte-any({high}, 100)"), true),
                (format!("lte-any({high}, 100)"), false),
                (format!("gt-any(100, {low})"), true),
                (format!("lt-any(100, {low})"), false),
                (format!("gt-any(100.5, {high})"), false),
                (format!("lt-any(100.5, {high})"), true),
                (format!("gt-any({high}, {low})"), true),
                (format!("lt-any({high}, {low})"), false),
                (format!("gt-any({low}, {low})"), false),
                (format!("gte-any({low}, {low})"), true),
                (format!("lte-any({low}, {low})"), true),
                // No `Any` needed: the checker reads the type as its number.
                (format!("gt({low}, 100)"), false),
                (format!("lt({low}, 100)"), true),
                (format!("gt({high}, {low})"), true),
            ]);
        }
        cases.extend([
            // Payloads of each kind inside one type.
            ("gt-any(Money(200), Money(80.5))".to_string(), true),
            ("lt-any(Money(200), Money(80.5))".to_string(), false),
            // A parameter or a field of the type, not only a constructor call.
            ("cost-over(Line(cost: Money(80.0)), 100.0)".to_string(), false),
            ("cost-over(Line(cost: Money(200.0)), 100.0)".to_string(), true),
            ("count-under(Count(80), 100)".to_string(), true),
            ("count-under(Count(200), 100)".to_string(), false),
            ("between-any(Money(80.0), 1, 100)".to_string(), true),
            ("between-any(Money(200.0), 1, 100)".to_string(), false),
            ("between-any(Count(80), 1, 100)".to_string(), true),
        ]);
        let exprs: Vec<&str> = cases.iter().map(|(expr, _)| expr.as_str()).collect();
        let src = format!(
            r#"::t ns
Money type Dec
Count type Int
Line type {{ cost: Money }}
gt-any fn (a: Any, b: Any): Any {{ gt(a, b) }}
gte-any fn (a: Any, b: Any): Any {{ gte(a, b) }}
lt-any fn (a: Any, b: Any): Any {{ lt(a, b) }}
lte-any fn (a: Any, b: Any): Any {{ lte(a, b) }}
between-any fn (x: Any, low: Any, high: Any): Any {{ between(x, low, high) }}
cost-over fn (line: Line, limit: Dec): Bool {{ gt(line.cost, limit) }}
count-under fn (count: Count, limit: Int): Bool {{ lt(count, limit) }}
[{}]"#,
            exprs.join(", ")
        );
        let expected = Val::vec(cases.iter().map(|(_, want)| Val::Bool(*want)).collect());
        assert_same_with_and_without_jit(&src, &expected);
    }

    /// The answer a comparison gives a named number decides a branch the same
    /// way in both tiers, and in a pipeline: an Err here would read as false.
    #[test]
    fn named_numbers_take_the_right_branch() {
        let src = r#"::t ns
Money type Dec
Count type Int
Line type { cost: Money }
by-if fn (cost: Any, limit: Any): Str { if(gt(cost, limit), "over", "within") }
by-cond fn (cost: Any, limit: Any): Str {
    cond {
        gt(cost, limit) => { "over" }
        => { "within" }
    }
}
by-not fn (cost: Any, limit: Any): Bool { not(gt(cost, limit)) }
by-and fn (cost: Any, limit: Any): Bool { and(gt(cost, 0), lt(cost, limit)) }
over fn (lines: Vec, limit: Any): Int { length(filter(lines, gt(%.cost, limit))) }
counted fn (items: Vec, limit: Any): Int {
    reduce(items, (total, item) { if(lt(item, limit), add(total, 1), total) }, 0)
}
[
    by-if(Money(200.0), 100), by-if(Money(80.0), 100),
    by-if(Count(200), 100), by-if(Count(80), 100),
    by-cond(Money(200.0), 100), by-cond(Money(80.0), 100),
    by-not(Money(80.0), 100), by-not(Money(200.0), 100),
    by-and(Money(80.0), 100), by-and(Money(200.0), 100),
    over([Line(cost: Money(80.0)), Line(cost: Money(200.0))], 100),
    length(filter([Money(80.0), Money(200.0)], gt(%, 100))),
    counted([Count(80), Count(200), Count(99)], 100),
]"#;
        let expected = val!([
            "over", "within", "over", "within", "over", "within", true, false, true, false, 1, 1, 2
        ]);
        assert_same_with_and_without_jit(src, &expected);
    }

    /// A `where` predicate compares the same way, so a constraint on a named
    /// number holds the number to its bound in both directions.
    #[test]
    fn constraints_compare_named_numbers_as_their_numbers() {
        let src = r#"::t ns
Money type Dec
Count type Int
Capped type { cost: Money where lte(%, 100) }
Owed type { amount: Money where gt(%, 0) }
Few type { count: Count where lt(%, 10) }
capped fn (cost: Any): Bool { is-err(Capped(cost: cost)) }
owed fn (amount: Any): Bool { is-err(Owed(amount: amount)) }
few fn (count: Any): Bool { is-err(Few(count: count)) }
[
    capped(Money(80.0)), capped(Money(200.0)), capped(Money(100.0)),
    owed(Money(5.0)), owed(Money(-5.0)),
    few(Count(9)), few(Count(10)),
]"#;
        let expected = val!([false, true, false, false, true, false, true]);
        assert_same_with_and_without_jit(src, &expected);
    }

    /// Operands with no order give an Err, as `add` does for a value that isn't
    /// a number, and never an answer read from how the values print. Compiled
    /// code keeps that Err a value, so each tier sees the same thing, including
    /// where a function has already run on numbers.
    #[test]
    fn a_comparison_with_no_order_gives_an_err_in_both_tiers() {
        let operands = [
            "Money(80.0), null",
            "null, Money(80.0)",
            "Count(80), \"100\"",
            "null, 1",
            "1, null",
            "\"b\", 1",
            "[10], [9]",
            "{a: 1}, {a: 2}",
            "Point(x: 1), Point(x: 2)",
            "Temp.Celsius(30.0), 100",
            "Temp.Celsius(30.0), Temp.Fahrenheit(80.0)",
        ];
        let calls: Vec<String> = operands
            .iter()
            .map(|args| {
                format!(
                    "[is-err(gt-any({args})), is-err(lt-any({args})), \
                     is-err(gte-any({args})), is-err(lte-any({args})), \
                     tested({args}), kept({args}), negated({args})]"
                )
            })
            .collect();
        let src = format!(
            r#"::t ns
Money type Dec
Count type Int
Point type {{ x: Int }}
Temp enum {{ Celsius(Dec), Fahrenheit(Dec) }}
gt-any fn (a: Any, b: Any): Bool {{ gt(a, b) }}
gte-any fn (a: Any, b: Any): Any {{ gte(a, b) }}
lt-any fn (a: Any, b: Any): Any {{ lt(a, b) }}
lte-any fn (a: Any, b: Any): Any {{ lte(a, b) }}
tested fn (a: Any, b: Any): Str {{ if(gt(a, b), "then", "else") }}
kept fn (a: Any, b: Any): Bool {{
    result gt(a, b)
    is-err(result)
}}
negated fn (a: Any, b: Any): Bool {{ not(lt(a, b)) }}
[gt-any(2, 1), lt-any(2, 1), gte-any(2, 1), lte-any(2, 1), tested(2, 1), kept(2, 1), negated(2, 1)]
[{}]"#,
            calls.join(", ")
        );
        let row = val!([true, true, true, true, "else", true, true]);
        let expected = Val::vec(vec![row; operands.len()]);
        assert_same_with_and_without_jit(&src, &expected);
    }

    /// A field's kind isn't known when a function compiles, so compiled code
    /// reaches the comparison that takes any value. That comparison has to keep
    /// an Err a value: a raw Bool would turn it into `false`, and where the
    /// interpreter halts or returns the Err, the run would go on with an answer.
    #[test]
    fn a_compiled_comparison_on_a_field_keeps_its_err() {
        let src = r#"::t ns
Money type Dec
kept fn (m: Map): Bool {
    result gt(m.a, m.b)
    is-err(result)
}
returned fn (m: Map): Bool { lt(m.a, m.b) }
returned-any fn (m: Map): Any { gte(m.a, m.b) }
tested fn (m: Map): Str { if(lte(m.a, m.b), "then", "else") }
negated fn (m: Map): Bool { not(gt(m.a, m.b)) }
both fn (m: Map): Bool { and(gt(m.a, 0), lt(m.a, m.b)) }
good {a: 2, b: 1}
named {a: Money(200.0), b: 100}
bad {a: Money(80.0), b: null}
[
    kept(good), kept(good), kept(good), kept(named), kept(bad),
    returned(good), returned(good), returned(good), returned(named), is-err(returned(bad)),
    returned-any(good), returned-any(good), returned-any(named), is-err(returned-any(bad)),
    tested(good), tested(good), tested(good), tested(named), tested(bad),
    negated(good), negated(good), negated(good), negated(named), negated(bad),
    both(good), both(good), both(good), both(named),
]"#;
        let expected = val!([
            false, false, false, false, true,
            false, false, false, false, true,
            true, true, true, true,
            "else", "else", "else", "else", "else",
            false, false, false, false, true,
            false, false, false, false
        ]);
        assert_same_with_and_without_jit(src, &expected);
    }

    /// A compiled order on a field is owned, so it meets raw values where
    /// flows and calls join: a raw `true` read as a pointer would crash here.
    #[test]
    fn a_compiled_order_on_a_field_mixes_with_raw_results() {
        let src = r#"::t ns
Money type Dec
joined fn (m: Map, known: Bool): Bool {
    cond {
        known => { true }
        => { gt(m.a, m.b) }
    }
}
joined-other-way fn (m: Map, known: Bool): Bool {
    cond {
        known => { lt(m.a, m.b) }
        => { false }
    }
}
by-if fn (m: Map, known: Bool): Bool { if(known, gte(m.a, m.b), eq(m.a, m.b)) }
counted fn cond (m: Map, n: Int, total: Int): Int {
    eq(n, 0) => { total }
    gt(m.a, m.b) => { counted(m, sub(n, 1), add(total, 1)) }
    => { counted(m, sub(n, 1), total) }
}
last-is-over fn cond (m: Map, n: Int): Bool {
    eq(n, 0) => { gt(m.a, m.b) }
    => { last-is-over(m, sub(n, 1)) }
}
over {a: Money(200.0), b: 100}
under {a: Money(80.0), b: 100}
[
    joined(over, true), joined(over, false), joined(under, false), joined(under, true),
    joined(under, false), joined(over, false),
    joined-other-way(under, true), joined-other-way(over, true), joined-other-way(over, false),
    joined-other-way(under, true),
    by-if(over, true), by-if(under, true), by-if(under, false), by-if(over, true),
    counted(over, 5, 0), counted(under, 5, 0), counted(over, 5, 0),
    last-is-over(over, 3), last-is-over(under, 3), last-is-over(over, 3),
]"#;
        let expected = val!([
            true, true, false, true, false, true, true, false, false, true, true, false, false,
            true, 5, 0, 5, true, false, true
        ]);
        assert_same_with_and_without_jit(src, &expected);
    }

    /// The same on a field, with the Err consumed after compiling.
    #[test]
    fn a_compiled_comparison_on_a_field_halts_when_its_err_is_consumed() {
        let cases = [
            (
                "takes fn (x: Bool): Bool { x }\nprobe fn (m: Map): Bool { takes(gt(m.a, m.b)) }",
                "parameter `b` of `::hot::cmp/gt` expected Int | Dec, got Null",
                "(an Err passed to parameter `x` of ::t/takes;",
            ),
            (
                "probe fn (m: Map): Any {\n    result lte(m.a, m.b)\n    Str(result)\n}",
                "parameter `b` of `::hot::cmp/lte` expected Int | Dec, got Null",
                "(an Err passed",
            ),
        ];
        for (body, expected, consumed) in cases {
            let src = format!(
                "::t ns\nMoney type Dec\n{body}\nprobe({{a: 1, b: 2}})\nprobe({{a: 1, b: 2}})\nprobe({{a: 1, b: 2}})\nprobe({{a: Money(1.0), b: null}})"
            );
            for (mode, conf) in [
                ("jit", crate::val!({"jit": {"threshold": 1}})),
                ("interpreter", crate::val!({"jit": {"mode": "off"}})),
            ] {
                let error = compile_and_run_with_std_conf(&src, Some(conf))
                    .expect_err("the Err is consumed");
                assert!(
                    error.contains("Result error: ConstraintError.Violation")
                        && error.contains(expected)
                        && error.contains(consumed),
                    "{mode}: {error}\n{src}"
                );
            }
        }
    }

    /// A pipeline's comparison on a value with no order stops the run in both
    /// tiers, fused or not, as `add` does there.
    #[test]
    fn a_pipeline_comparison_with_no_order_halts() {
        let src = "::t ns\nMoney type Dec\nprobe fn (xs: Vec): Int { length(filter(xs, gt(%, 0))) }\nprobe([1, 2])\nprobe([1, 2])\nprobe([1, 2])\nprobe([1, null])";
        for (mode, conf) in [
            ("jit", crate::val!({"jit": {"threshold": 1}})),
            ("interpreter", crate::val!({"jit": {"mode": "off"}})),
        ] {
            let error = compile_and_run_with_std_conf(src, Some(conf))
                .expect_err("the predicate's Err is consumed");
            assert!(
                error.contains("parameter `a` of `::hot::cmp/gt` expected Int | Dec, got Null"),
                "{mode}: {error}"
            );
        }
    }

    /// Consuming that Err halts, and compiled code names what consumed it as
    /// the interpreter does, after running on numbers first.
    #[test]
    fn a_comparison_err_that_is_consumed_halts() {
        let cases = [
            (
                "takes fn (x: Bool): Bool { x }\nprobe fn (a: Any, b: Any): Bool { takes(gt(a, b)) }",
                "parameter `b` of `::hot::cmp/gt` expected Int | Dec, got Null",
                "(an Err passed to parameter `x` of ::t/takes;",
            ),
            (
                "probe fn (a: Any, b: Any): Any { concat(Str(lte(a, b)), \"x\") }",
                "parameter `b` of `::hot::cmp/lte` expected Int | Dec, got Null",
                "(an Err passed as argument 1 of ::hot::type/Str",
            ),
        ];
        for (body, expected, consumed) in cases {
            let src = format!("::t ns\nMoney type Dec\n{body}\nprobe(1, 2)\nprobe(1, 2)\nprobe(Money(1.0), null)");
            for (mode, conf) in [
                ("jit", crate::val!({"jit": {"threshold": 1}})),
                ("interpreter", crate::val!({"jit": {"mode": "off"}})),
            ] {
                let error = compile_and_run_with_std_conf(&src, Some(conf))
                    .expect_err("the Err is consumed");
                assert!(
                    error.contains("Result error: ConstraintError.Violation")
                        && error.contains(expected)
                        && error.contains(consumed),
                    "{mode}: {error}\n{src}"
                );
            }
        }
    }

    /// Values a comparison could already order keep their answers, read
    /// through a declared type as numbers are.
    #[test]
    fn strings_and_bools_keep_their_order() {
        let src = r#"::t ns
Code type Str
Flag type Bool
gt-any fn (a: Any, b: Any): Any { gt(a, b) }
lt-any fn (a: Any, b: Any): Any { lt(a, b) }
[
    gt-any("b", "a"), lt-any("b", "a"), gt-any(true, false), lt-any(true, false),
    gt-any(Code("b"), Code("a")), lt-any(Code("b"), "c"), gt-any(Flag(true), false),
]"#;
        let expected = val!([true, false, true, false, true, true, true]);
        assert_same_with_and_without_jit(src, &expected);
    }

    /// `sort` agrees with `lt`: named numbers go by the number they hold,
    /// whichever kind holds it, among plain numbers, and inside other values.
    #[test]
    fn sort_orders_named_numbers_by_the_number_they_hold() {
        let src = r#"::t ns
Money type Dec
Count type Int
shown fn (values: Vec): Vec { map(values, (value) { Str(untype(value)) }) }
costs fn (values: Vec): Vec { map(values, (value) { Str(untype(value.cost)) }) }
[
    shown(sort([Money(200), Money(80.5), Money(100.0), Money(9)])),
    shown(sort([Count(200), Count(80), Count(100)])),
    shown(sort([Money(200.0), 100, Money(80.0), 90.5, Count(95)])),
    shown(sort-by([Money(200), Money(80.5), Money(9)], (value) { value })),
    shown(sort-by([{n: 1}, {n: 2}], (value) { Money(sub(0, value.n)) }) |> map(%.n)),
    costs(sort([{cost: Money(200)}, {cost: Money(80.5)}])),
]"#;
        let expected = val!([
            ["9", "80.5", "100.0", "200"],
            ["80", "100", "200"],
            ["80.0", "90.5", "95", "100", "200.0"],
            ["9", "80.5", "200"],
            ["2", "1"],
            ["80.5", "200"]
        ]);
        assert_same_with_and_without_jit(src, &expected);
    }

    /// Serve `requests` HTTP requests on a local port with a fixed JSON reply,
    /// and return the port's base URL.
    fn serve_json(requests: usize) -> String {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let url = format!("http://{}", listener.local_addr().expect("addr"));
        std::thread::spawn(move || {
            for stream in listener.incoming().take(requests) {
                let Ok(mut stream) = stream else { return };
                let mut seen = Vec::new();
                let mut buf = [0u8; 1024];
                while !seen.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => seen.extend_from_slice(&buf[..n]),
                    }
                }
                let body = r#"{"secret":"account-123"}"#;
                let reply = format!(
                    "HTTP/1.1 404 Not Found\r\ncontent-type: application/json\r\nx-trace: abc\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(reply.as_bytes());
            }
        });
        url
    }

    /// A real response has its declared type, so `Target(response)` runs the
    /// `HttpResponse -> Target` arrow instead of copying fields, here dropping
    /// a body the arrow redacts. It used to be an untagged Map, so the arrow
    /// only ran for values built with `HttpResponse(...)`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn real_http_response_runs_a_declared_arrow() {
        let src = |url: &str| {
            format!(
                r#"::t ns
::http ::hot::http
HttpResponse ::http/HttpResponse
HttpRequest ::http/HttpRequest
Target type {{ status: Int, body: Any, message: Str? }}
HttpResponse -> Target fn (r: HttpResponse): Target {{
    Target({{status: r.status, body: "redacted", message: `arrow ran ${{r.status}}`}})
}}
typed-param fn (x: HttpResponse): Target {{ Target(x) }}
describe fn match (r: Any): Str {{
    HttpResponse => {{ "a response" }}
    => {{ "something else" }}
}}
probe fn (): Vec {{
    r ::http/request("GET", "{url}", {{}}, "")
    fetched ::http/get("{url}")
    sent ::http/request(HttpRequest({{method: "GET", url: "{url}"}}))
    direct Target(r)
    via-param typed-param(r)
    via-get Target(fetched)
    via-request Target(sent)
    tagged from-json(to-json(r))
    plain from-json(to-json(untype(r)))
    spread {{...r, extra: 1}}
    [
        direct.message, direct.body, via-param.message,
        via-get.message, via-request.message,
        r.status, r.body.secret, get(r.headers, "x-trace"),
        get(r, "status"), is-type(r, HttpResponse), describe(r),
        ::http/is-ok-response(r), is-map(untype(r)),
        is-type(tagged, HttpResponse), is-type(plain, HttpResponse), plain.status,
        spread.status, get(assoc(r, "status", 201), "status"),
    ]
}}
probe()
probe()
probe()"#
            )
        };
        let expected = Val::vec(vec![
            Val::from("arrow ran 404"),
            Val::from("redacted"),
            Val::from("arrow ran 404"),
            Val::from("arrow ran 404"),
            Val::from("arrow ran 404"),
            Val::Int(404),
            Val::from("account-123"),
            Val::from("abc"),
            Val::Int(404),
            Val::Bool(true),
            Val::from("a response"),
            Val::Bool(false),
            Val::Bool(true),
            Val::Bool(true),
            Val::Bool(false),
            Val::Int(404),
            Val::Int(404),
            Val::Int(201),
        ]);
        for conf in [
            crate::val!({"jit": {"mode": "disabled"}}),
            crate::val!({"jit": {"threshold": 1}}),
        ] {
            // HTTP natives block on the runtime, so they run off its threads.
            let program = src(&serve_json(9));
            let run_conf = conf.clone();
            let out = tokio::task::spawn_blocking(move || {
                compile_and_run_with_std_conf(&program, Some(run_conf))
            })
            .await
            .expect("the run finishes")
            .unwrap_or_else(|e| panic!("{conf:?}: {e}"));
            assert_eq!(out, expected, "{conf:?}");
        }
    }

    /// A lambda bound at top level and called by name receives an Err in a
    /// `Result` parameter. The by-name call found only functions named `f`,
    /// not the lambda its dispatch runs, so the argument was consumed.
    #[test]
    fn top_level_lambda_with_result_parameter_receives_err() {
        let src = r#"::t ns
f (x: Result) { is-err(x) }
r err("boom")
[f(err("boom")), f(r), f(ok(1))]"#;
        assert_same_with_and_without_jit(
            src,
            &Val::vec(vec![Val::Bool(true), Val::Bool(true), Val::Bool(false)]),
        );
    }

    /// `Name({...})` inside a custom constructor of a field-less `Name type fn`
    /// type reaches the default Map constructor. These types had no default
    /// constructor, so the inner call resolved back to a custom overload and
    /// never returned (the shipped `Email` and `Point` examples hung).
    #[test]
    fn field_less_type_fn_constructor_builds_through_default_map_constructor() {
        let email = r#"::t ns
Email type fn
(value: Str): Email { Email({value,}) },
(local: Str, domain: Str): Email { Email({value: `${local}@${domain}`}) }
a Email("a@b.com")
b Email("x", "y.com")
c Email({value: "m@b.com"})
[a.value, b.value, c.value, Str(is-type(a, Email))]"#;
        assert_same_with_and_without_jit(
            email,
            &strs(&["a@b.com", "x@y.com", "m@b.com", "true"]),
        );

        let point = r#"::t ns
Point type fn (x: Int, y: Int): Point { Point({x, y}) }
p Point(10, 20)
[p.x, p.y]"#;
        assert_same_with_and_without_jit(point, &Val::vec(vec![Val::Int(10), Val::Int(20)]));
    }

    /// A Map that is not a literal (a variable or a call result) selects the
    /// type's default Map constructor at runtime, as a literal does at compile
    /// time. It used to be coerced into the `(value: Str)` overload, which
    /// stored the stringified Map; inside the constructor's own body the
    /// by-name call re-entered that overload until the recursion limit.
    #[test]
    fn non_literal_map_arg_reaches_default_map_constructor() {
        let struct_form = r#"::t ns
Email type { value: Str }
Email fn (value: Str): Email { Email({value,}) }
m {value: "var@b.com"}
get-m fn (): Map { {value: "call@b.com"} }
[Email(m).value, Email(get-m()).value, Email("str@b.com").value]"#;
        assert_same_with_and_without_jit(
            struct_form,
            &strs(&["var@b.com", "call@b.com", "str@b.com"]),
        );

        let own_body = r#"::t ns
Slug type fn (value: Str): Slug {
    data {value: lowercase(value)}
    Slug(data)
}
[Slug("Hello").value, Slug("World").value, Slug("Again").value]"#;
        assert_same_with_and_without_jit(own_body, &strs(&["hello", "world", "again"]));
    }

    /// A Map reaches a one-parameter custom constructor whose type takes a
    /// Map wherever `Map` appears in it. Only `Map | Str` used to: the
    /// constructor was keyed by the first member of its union, so with
    /// `Str | Map`, `Map?` or `Map<Str, Any>` Maps went to the default
    /// constructor instead.
    #[test]
    fn map_args_reach_a_constructor_whose_type_takes_a_map() {
        for param in ["Map | Str", "Str | Map", "Map?", "Map<Str, Any>"] {
            let src = format!(
                r#"::t ns
Box type {{ value: Any }}
fn (m: {param}) {{ Box({{value: ["custom", m]}}) }}
m {{value: 2}}
[Box({{value: 1}}).value, Box(m).value, ::t/Box({{value: 3}}).value]"#
            );
            assert_same_with_and_without_jit(
                &src,
                &crate::val!([
                    ["custom", {"value": 1}],
                    ["custom", {"value": 2}],
                    ["custom", {"value": 3}]
                ]),
            );
        }

        // `Any` and untyped parameters leave Maps to the default constructor.
        for param in ["v: Any", "v"] {
            let src = format!(
                r#"::t ns
Box type {{ value: Any }}
fn ({param}) {{ Box({{value: ["custom", v]}}) }}
[Box(1).value, Box({{value: 2}}).value]"#
            );
            assert_same_with_and_without_jit(&src, &crate::val!([["custom", 1], 2]));
        }
    }

    /// Of two constructors that take a Map, the one typed `Map` gets Maps
    /// before a union, in either declaration order.
    #[test]
    fn a_map_constructor_takes_maps_before_a_union_constructor() {
        let constructors = [
            "(m: Map) { Box({value: [\"map\", m]}) }",
            "(m: Str | Map) { Box({value: [\"union\", m]}) }",
        ];
        for [first, second] in [constructors, [constructors[1], constructors[0]]] {
            let src = format!(
                r#"::t ns
Box type {{ value: Any }}
fn {first},
{second}
m {{value: 2}}
[Box({{value: 1}}).value, Box(m).value, Box("s").value]"#
            );
            assert_same_with_and_without_jit(
                &src,
                &crate::val!([["map", {"value": 1}], ["map", {"value": 2}], ["union", "s"]]),
            );
        }
    }

    /// Custom constructors still build through the default constructor when
    /// another one takes Maps. A Map literal in any constructor's body calls
    /// the default one, and the constructor that takes the Map can pass it on
    /// with `Name(map)`. Both used to depend on declaration order: a body
    /// reached a Map constructor declared before it, and passing the Map on
    /// after another one-parameter constructor recursed until the limit.
    #[test]
    fn constructors_build_through_the_default_when_another_takes_maps() {
        let literal_in_later_body = r#"::t ns
Box type { value: Any }
fn (m: Map) { Box({value: ["map", m]}) },
(s: Str) { Box({value: s}) }
[Box("s").value, Box({value: 1}).value]"#;
        assert_same_with_and_without_jit(
            literal_in_later_body,
            &crate::val!(["s", ["map", {"value": 1}]]),
        );

        let pass_the_map_on = r#"::t ns
Box type { value: Any }
fn (n: Int) { Box({value: n}) },
(m: Str | Map) { Box(merge(m, {value: ["seen", m.value]})) }
m {value: 3}
[Box(1).value, Box({value: 2}).value, Box(m).value]"#;
        assert_same_with_and_without_jit(
            pass_the_map_on,
            &crate::val!([1, ["seen", 2], ["seen", 3]]),
        );
    }

    /// A call defers its arguments for the overload it resolves to. With a
    /// lazy one-parameter constructor, `Box({value: 2})` resolves to the
    /// default constructor but deferred the Map for the lazy one, so the
    /// default constructor got a thunk. Plain functions whose overloads mix
    /// lazy and evaluated parameters had the same problem.
    #[test]
    fn calls_defer_arguments_for_the_overload_they_resolve_to() {
        let lazy_constructor = r#"::t ns
Box type { value: Any }
fn (lazy v: Str) { Box({value: `lazy:${do(v)}`}) }
[Box({value: 2}).value, Box({value: add(1, 1)}).value, ::t/Box({value: 3}).value, Box("s").value]"#;
        assert_same_with_and_without_jit(lazy_constructor, &crate::val!([2, 2, 3, "lazy:s"]));

        let overloads = [
            "(lazy x: Str): Str { `lazy:${do(x)}` }",
            "(x: Int): Str { Str(add(x, 1)) }",
        ];
        for [first, second] in [overloads, [overloads[1], overloads[0]]] {
            let src = format!(
                r#"::t ns
g fn
{first},
{second}
[g("a"), g(1), ::t/g("b"), ::t/g(2)]"#
            );
            assert_same_with_and_without_jit(&src, &strs(&["lazy:a", "2", "lazy:b", "3"]));
        }
    }

    /// Same-arity overloads dispatch on runtime argument types whichever
    /// overload is declared last (the compiler's arity-only fallback key), for
    /// direct calls, self tail calls, and calls made from JIT-compiled code.
    #[test]
    fn same_arity_overloads_dispatch_on_runtime_arg_types() {
        let direct = r#"::t ns
f fn
(x: Str): Str { "str" },
(x: Map): Str { "map" }
g fn
(x: Map): Str { "map" },
(x: Str): Str { "str" }
m {a: 1}
s "hi"
[f(m), f(s), g(m), g(s), f({a: 1}), g("lit")]"#;
        assert_same_with_and_without_jit(
            direct,
            &strs(&["map", "str", "map", "str", "map", "str"]),
        );

        // The Vec overload's `kind(first(x))` resolves statically to itself
        // and is a tail call; at runtime its Str argument selects the Str
        // overload. Compiled code would make that self call natively, so the
        // function must stay interpreted.
        let self_tail_call = r#"::t ns
kind fn
(x: Str): Str { `str:${x}` },
(x: Vec): Str {
    cond {
        is-vec(x) => { kind(first(x)) }
        => { "vec-overload-got-non-vec" }
    }
}
[kind(["abc"]), kind(["def"]), kind(["ghi"]), kind("jkl")]"#;
        assert_same_with_and_without_jit(
            self_tail_call,
            &strs(&["str:abc", "str:def", "str:ghi", "str:jkl"]),
        );

        // `pick` is compiled after one call; its call to `g` goes through the
        // JIT's VM trampoline, which must dispatch the same way.
        let from_compiled_caller = r#"::t ns
g fn
(x: Map): Str { "map" },
(x: Str): Str { "str" }
pick fn (v: Any): Str { g(v) }
m {a: 1}
[pick(m), pick(m), pick(m), pick(m)]"#;
        assert_same_with_and_without_jit(
            from_compiled_caller,
            &strs(&["map", "map", "map", "map"]),
        );
    }

    /// Run `src` with the JIT at its default, compiling after one call, and
    /// disabled: each must produce `expected`.
    fn assert_same_in_every_mode(src: &str, expected: &Val) {
        for conf in [
            None,
            Some(crate::val!({"jit": {"threshold": 1}})),
            Some(crate::val!({"jit": {"mode": "disabled"}})),
        ] {
            let label = format!("{conf:?}");
            let out = compile_and_run_with_std_conf(src, conf)
                .unwrap_or_else(|e| panic!("{label} run failed: {e}\n{src}"));
            assert_eq!(&out, expected, "{label} result for:\n{src}");
        }
    }

    /// Run `src` in every mode; each must fail with a message containing
    /// `expected`.
    fn assert_fails_in_every_mode(src: &str, expected: &str) {
        for conf in [
            None,
            Some(crate::val!({"jit": {"threshold": 1}})),
            Some(crate::val!({"jit": {"mode": "disabled"}})),
        ] {
            let label = format!("{conf:?}");
            match compile_and_run_with_std_conf(src, conf) {
                Ok(out) => assert!(
                    out.is_err() && out.to_string().contains(expected),
                    "{label}: expected a failure with {expected:?}, got {out:?}\n{src}"
                ),
                Err(e) => assert!(
                    e.contains(expected),
                    "{label}: expected a failure with {expected:?}, got {e}\n{src}"
                ),
            }
        }
    }

    /// `"0"` and `0` are one item of a Vec, but two entries of a Map: writing
    /// one of them doesn't replace the other, which has just been read.
    #[test]
    fn writing_a_position_leaves_the_entry_named_like_it() {
        let src = r#"::t ns
by-int fn (a: Map): Vec { x a["0"]
 a[0] 99
 [x, a] }
by-name fn (a: Map): Vec { x a[0]
 a["0"] 99
 [x, a] }
by-other-name fn (a: Map): Vec { x a["0"]
 a["00"] 99
 [x, a] }
item fn (a: Vec): Vec { x a["0"]
 a[0] 99
 [x, a] }
same fn (a: Map): Vec { x a["0"]
 a["0"] concat(x, [3])
 [length(x), a] }
fresh fn (n: Int): Map { m {"0": [n, 2]}
 m[0] [n, 4]
 m }
run fn (n: Int): Vec {
    [
        by-int(fresh(n)), by-name(fresh(n)), by-other-name(fresh(n)),
        item([[n, 2], 5]), same(fresh(n))
    ]
}
run(1)
run(1)
run(1)"#;
        let map = |entries: Vec<(Val, Val)>| Val::map(entries.into_iter().collect());
        let (name, position) = (Val::from("0"), Val::Int(0));
        let (named, placed) = (val!([1, 2]), val!([1, 4]));
        let expected = Val::vec(vec![
            Val::vec(vec![
                named.clone(),
                map(vec![(name.clone(), named.clone()), (position.clone(), val!(99))]),
            ]),
            Val::vec(vec![
                placed.clone(),
                map(vec![(name.clone(), val!(99)), (position.clone(), placed.clone())]),
            ]),
            Val::vec(vec![
                named.clone(),
                map(vec![
                    (name.clone(), named.clone()),
                    (position.clone(), placed.clone()),
                    (Val::from("00"), val!(99)),
                ]),
            ]),
            val!([[1, 2], [99, 5]]),
            Val::vec(vec![
                val!(2),
                map(vec![(name, val!([1, 2, 3])), (position, placed)]),
            ]),
        ]);
        assert_same_in_every_mode(src, &expected);
    }

    /// A choice among overloads that test their argument (a refinement, a
    /// literal union) depends on the value, so a by-name call doesn't keep
    /// it for the next call with an argument of the same type: `-5` after `5`
    /// used to reach the `Pos` overload and fail its check.
    #[test]
    fn by_name_dispatch_to_a_tested_overload_is_not_cached_by_type() {
        let src = r#"::t ns
Pos type Int where gt(%, 0)
Fruit type "apple" | "pear"
pos-or-int fn
(x: Pos): Str { "Pos" },
(x: Int): Str { "Int" }
fruit-or-str fn
(x: Fruit): Str { "Fruit" },
(x: Str): Str { "Str" }
f ::t/pos-or-int
g ::t/fruit-or-str
[f(5), f(-5), f(6), g("apple"), g("kiwi"), call(::t/pos-or-int, [-1]),
 map([3, -3], ::t/pos-or-int), ::t/pos-or-int(...[-2])]"#;
        assert_same_in_every_mode(
            src,
            &crate::val!([
                "Pos",
                "Int",
                "Pos",
                "Fruit",
                "Str",
                "Int",
                ["Pos", "Int"],
                "Int"
            ]),
        );
    }

    /// `call`, `map` and the other callers of a function by name fail a call
    /// no overload accepts, as a direct call does, rather than run one of
    /// them on an argument it doesn't declare.
    #[test]
    fn a_call_by_name_no_overload_accepts_fails() {
        let overloads = r#"::t ns
A type { a: Int }
B type { b: Int }
f fn
(x: A): Str { "A" },
(x: B): Str { "B" }
"#;
        for call in ["call(::t/f, [5])", "map([5], ::t/f)", "filter([5], ::t/f)"] {
            assert_fails_in_every_mode(&format!("{overloads}{call}"), "No overload of `f`");
        }
        // An argument one of them takes still reaches it.
        assert_same_in_every_mode(
            &format!("{overloads}[call(::t/f, [B({{b: 1}})]), map([A({{a: 1}})], ::t/f)]"),
            &crate::val!(["B", ["A"]]),
        );
    }

    /// A map that holds a `$type` key among other data (parsed JSON) is a
    /// plain Map, not a Hot value of that type: dispatch takes it to a `Map`
    /// parameter, a Result check doesn't take it for an Ok or an Err, and a
    /// record built from it keeps its fields.
    #[test]
    fn maps_holding_a_type_key_are_data() {
        let src = r#"::t ns
R type { name: Str }
d fn
(x: Null): Str { "Null" },
(x: Map): Str { "Map" },
(x: Int): Str { "Int" }
m fn
(x: Map): Str { "Map" },
(x: Map | Int): Str { "Map|Int" }
ok-like from-json("{\"$type\": \"::hot::type/Result.Ok\", \"extra\": 1}")
err-like from-json("{\"$type\": \"::hot::type/Result.Err\", \"extra\": 1}")
cust from-json("{\"$type\": \"customer\", \"name\": \"A\"}")
forged from-json("{\"$type\": \"foo\", \"$val\": 123, \"name\": \"Alice\"}")
[call(::t/d, [ok-like]), call(::t/m, [cust]), get(ok-like, "extra"), is-err(err-like),
 is-type(forged, ::t/R), get(::t/R(forged), "name"), is-type(::t/R(forged), ::t/R)]"#;
        assert_same_in_every_mode(
            src,
            &crate::val!(["Map", "Map", 1, false, false, "Alice", true]),
        );
    }

    /// A type over a built-in one that holds null (`OptInt(null)`,
    /// `Box(null)`) is null at a nullable parameter, as its check takes it.
    #[test]
    fn a_type_holding_null_dispatches_to_a_nullable_parameter() {
        let src = r#"::t ns
OptInt type Int?
Box type Any
f fn
(x: Int?): Str { "Int?" },
(x: Str): Str { "Str" }
[call(::t/f, [OptInt(null)]), call(::t/f, [Box(null)]), call(::t/f, [OptInt(5)])]"#;
        assert_same_in_every_mode(src, &crate::val!(["Int?", "Int?", "Int?"]));
    }

    /// A parameter no entry check guards (a union naming a declared type,
    /// `Fn`, a declared type sharing a built-in's name) isn't handed an
    /// argument it doesn't take when no overload accepts it.
    #[test]
    fn an_unchecked_parameter_is_not_handed_what_it_does_not_take() {
        for param in ["A | Int", "AI", "Fn", "::hot::store/Map"] {
            let src = format!(
                r#"::t ns
A type {{ a: Int }}
B type {{ b: Int }}
AI type A | Int
f fn
(x: {param}): Str {{ "first" }},
(x: B): Str {{ "B" }}
call(::t/f, ["s"])"#
            );
            assert_fails_in_every_mode(&src, "No overload of `f`");
        }
    }

    /// A union's constructor builds a nested union's value through that
    /// union's own constructor, and an alias's through the type it names:
    /// `U(42)` on `U type AB | Str` is no `AB`, and an open enum's alias
    /// leaves a Map it can't place as it is.
    #[test]
    fn union_members_are_built_by_their_own_constructors() {
        let types = r#"::t ns
A type { a: Int }
B type { b: Int }
AB type A | B
U type AB | Str
E
enum open {
  X(Int),
  Y(Str)
}
EA type E
U2 type EA | Str
as-any fn (x: Any): Any { x }
"#;
        assert_fails_in_every_mode(&format!("{types}::t/U(::t/as-any(42))"), "U");
        assert_same_in_every_mode(
            &format!(
                "{types}[::t/U2(::t/as-any({{k: 1}})), ::t/U(::t/as-any(\"s\")), is-type(::t/U(::t/as-any({{a: 1}})), ::t/A)]"
            ),
            &crate::val!([{"k": 1}, "s", true]),
        );
    }

    /// Dispatch reads an alias of a union as the union, an optional alias
    /// of `Any` as taking anything, and an optional alias of a declared type
    /// that shares a built-in's name (`::hot::store/Map?`) as that type.
    #[test]
    fn dispatch_expands_aliases_as_it_does_their_targets() {
        let src = r#"::t ns
P type Int where gt(%, 0)
U type P | Str
AliasU type U
OA type Any?
OptStore type ::hot::store/Map?
Q type { q: Int }
f fn
(x: AliasU): Str { "AliasU" },
(x: Str): Str { "Str" }
k fn
(x: OA): Str { "OA" },
(x: Str): Str { "Str" }
g fn
(x: OptStore): Str { "OptStore" },
(x: Int): Str { "Int" }
[call(::t/f, ["s"]), call(::t/f, [5]), call(::t/k, [5]), call(::t/k, [null]),
 call(::t/g, [::hot::store/Map({name: "x"})]), call(::t/g, [null])]"#;
        assert_same_in_every_mode(
            src,
            &crate::val!(["Str", "AliasU", "OA", "OA", "OptStore", "OptStore"]),
        );
        // Another record is no `::hot::store/Map`.
        let types = &src[..src.find("\n[call").map_or(src.len(), |at| at + 1)];
        assert_fails_in_every_mode(
            &format!("{types}call(::t/g, [::t/Q({{q: 1}})])"),
            "expected Int",
        );
    }
    /// A union of types ranks each member as it would rank on its own: a
    /// `Str` overload is more specific for `"hi"` than `Pos | Str`, and `Null`
    /// for null than `Pos?`. An optional alias of a record (`Draft?`) takes
    /// the record and null.
    #[test]
    fn a_union_or_optional_alias_ranks_by_its_members() {
        let src = r#"::t ns
Pos type Int where gt(%, 0)
U type Pos | Str
OptPos type Pos?
Draft type { x: Int }
OptDraft type Draft?
as-any fn (x: Any): Any { x }
f fn
(x: U): Str { "U" },
(x: Str): Str { "Str" }
g fn
(x: OptPos): Str { "OptPos" },
(x: Null): Str { "Null" }
h fn
(x: OptDraft): Str { "OptDraft" },
(x: Int): Str { "Int" }
[f(as-any("hi")), f(as-any(5)), g(as-any(null)), g(as-any(3)),
 h(as-any(Draft({x: 1}))), h(as-any(null)), h(as-any(1))]"#;
        assert_same_in_every_mode(
            src,
            &crate::val!(["Str", "U", "Null", "OptPos", "OptDraft", "OptDraft", "Int"]),
        );
    }

    /// Dispatch ranks a parameter by what its check makes of the value: a
    /// Dec with a fraction is no `Int`, and a type over `Int?` holding null
    /// reaches a `Null` parameter.
    #[test]
    fn overload_ranking_reads_the_value_a_parameter_check_reads() {
        let src = r#"::t ns
OptInt type Int?
as-any fn (x: Any): Any { x }
f fn
(x: Int): Str { "Int" },
(x: Any): Str { "Any" }
g fn
(x: Null): Str { "Null" },
(x: Str): Str { "Str" }
k fn
(x: Int): Str { "Int" },
(x: Null): Str { "Null" }
[f(as-any(1.5)), f(as-any(2.0)), f(as-any(1.5)), g(as-any(OptInt(null))),
 k(as-any(OptInt(5))), k(as-any(OptInt(null))), k(as-any(OptInt(6)))]"#;
        assert_same_in_every_mode(
            src,
            &crate::val!(["Any", "Int", "Any", "Null", "Int", "Null", "Int"]),
        );
    }

    /// A union's constructor builds a value of one of its members, and a
    /// member's constructor refuses what it doesn't take: `42` is no record,
    /// and a closed enum has no values but its variants. A built-in numeric
    /// member converts an exact number.
    #[test]
    fn a_union_constructor_builds_only_a_value_of_a_member() {
        let types = r#"::t ns
Aa type { a: Int }
U type Aa | Str
CE enum { X(Int), Y(Str) }
UE type CE | Bool
UD type Aa | Dec
as-any fn (x: Any): Any { x }
"#;
        for call in ["U(as-any(42))", "UE(as-any(5))", "UE(as-any({bad: 1}))"] {
            let out = compile_and_run_with_std_conf(&format!("{types}{call}"), None);
            assert!(
                matches!(&out, Ok(v) if v.is_err()) || out.is_err(),
                "{call} should be refused, got {out:?}"
            );
        }
        assert_same_in_every_mode(
            &format!(
                "{types}[U(as-any({{a: 1}})), U(as-any(\"s\")), UD(as-any(1)), is-type(UD(as-any(1)), Dec)]"
            ),
            &crate::val!([
                {"$type": "::t/Aa", "$val": {"a": 1}},
                "s",
                (Val::Dec(fastnum::D256::from(1))),
                true
            ]),
        );
    }
    /// A record field refuses a record of another type unless the field's
    /// type declares a constructor taking it, and the type that constructor
    /// declares is the one of its own namespace: a same-named record of
    /// another namespace used to be copied across under the field's tag.
    #[test]
    fn a_constructor_taking_a_type_does_not_take_a_same_named_one() {
        let src = r#"::a ns
Draft type { x: Int }
Order type { x: Int, src: Str }
Order fn (d: Draft): Order { Order({x: d.x, src: "draft"}) }
Holder type { o: Order }

::b ns
Draft type { x: Int, src: Str }
as-any fn (x: Any): Any { x }
[::a/Holder(as-any({o: ::a/Draft({x: 1})})), ::a/Holder(as-any({o: Draft({x: 2, src: "b"})}))]"#;
        let out = compile_and_run_with_std_conf(src, None).expect("run");
        let Val::Vec(items) = &out else {
            panic!("expected a Vec, got {out:?}");
        };
        assert_eq!(
            items[0],
            crate::val!({"$type": "::a/Holder", "$val": {"o": {"$type": "::a/Order", "$val": {"x": 1, "src": "draft"}}}}),
        );
        assert!(items[1].is_err(), "a ::b/Draft is no ::a/Order: {out:?}");
    }

    /// Same-arity overloads whose parameter types share a short name reach the
    /// overload of the argument's own type, whichever is declared last and
    /// however the type is written, on a direct call or as a callback. Dispatch
    /// used to compare short names, so every value tied and went to the overload
    /// declared last, and a callback didn't dispatch at all.
    #[test]
    fn same_named_parameter_types_dispatch_to_their_own_overload() {
        let src = r#"::a ns
E1 type { n: Int }
Kind enum open { Plain }

::b ns
E1 type { n: Int }
Kind enum open { Plain }

::one ns
E1 ::a/E1

::two ns
E1 ::one/E1

::imports ns
Ours ::a/E1
Theirs ::b/E1
imported fn
(x: Ours): Any { "a" },
(x: Theirs): Any { "b" }
imported-any fn (x: Any): Any { imported(x) }

::local ns
E1 type { n: Int }
mixed fn
(x: E1): Any { "local" },
(x: ::a/E1): Any { "a" },
(x: ::b/E1): Any { "b" }
mixed-any fn (x: Any): Any { mixed(x) }
make fn (): Any { E1({n: 1}) }

::c ns
::first ::a
::second ::b
a-last fn
(x: ::b/E1): Any { "b" },
(x: ::a/E1): Any { "a" }
b-last fn
(x: ::a/E1): Any { "a" },
(x: ::b/E1): Any { "b" }
aliased fn
(x: ::first/E1): Any { "a" },
(x: ::second/E1): Any { "b" }
nullable fn
(x: ::first/E1?): Any { "a" },
(x: ::second/E1?): Any { "b" }
union fn
(x: ::first/E1 | Str): Any { "a" },
(x: ::second/E1 | Int): Any { "b" }
two-args fn
(n: Int, x: ::a/E1): Any { "a" },
(n: Int, x: ::b/E1): Any { "b" }
variants fn
(x: ::a/Kind): Any { "a" },
(x: ::b/Kind): Any { "b" }
apply-all fn (x: Any): Vec {
    [
        a-last(x), b-last(x), aliased(x), nullable(x), union(x), two-args(1, x),
        ::imports/imported-any(x), ::local/mixed-any(x)
    ]
}
variants-any fn (x: Any): Any { variants(x) }
reexported fn
(x: ::two/E1): Any { "own type" },
(x: Any): Any { "any" }
reexported-any fn (x: Any): Any { reexported(x) }
by-name fn (xs: Vec): Vec { map(xs, b-last) }

::t ns
a-val ::a/E1({n: 1})
b-val ::b/E1({n: 1})
run fn (): Vec {
    from-a ::c/apply-all(a-val)
    from-b ::c/apply-all(b-val)
    named ::c/by-name([a-val, b-val, a-val])
    [
        ...from-a, ...from-b,
        ::c/variants-any(::a/Kind.Plain), ::c/variants-any(::b/Kind.Plain),
        ...named,
        ::local/mixed-any(::local/make()),
        ::c/reexported-any(a-val), ::c/reexported-any(b-val)
    ]
}
run()
run()
run()"#;
        let expected = strs(&[
            "a", "a", "a", "a", "a", "a", "a", "a", //
            "b", "b", "b", "b", "b", "b", "b", "b", //
            "a", "b", //
            "a", "b", "a", //
            "local", //
            "own type", "any",
        ]);
        for conf in [None, Some(val!({"jit": {"threshold": 1}}))] {
            let out = compile_and_run_project_with_std_conf(src, conf)
                .unwrap_or_else(|e| panic!("run failed: {e}"));
            assert_eq!(out, expected);
        }
    }

    /// An untyped (`Any`) overload is reachable whichever order it is
    /// declared in, and the most specific overload that accepts the arguments
    /// wins: a single type, then a union or nullable type, then `Any`. The
    /// untyped overload's key used to be taken over by a later same-arity
    /// overload, so `k("x")` reached `(x: Map)`.
    #[test]
    fn untyped_overload_is_reachable_and_most_specific_wins() {
        let src = r#"::t ns
k fn
(x: Any): Str { "any" },
(x: Map): Str { "map" }
k2 fn
(x: Map): Str { "map" },
(x: Any): Str { "any" }
u fn
(x: Any): Str { "any" },
(x: Int | Dec): Str { "num" }
n fn
(x: Str?): Str { "opt-str" },
(x: Any): Str { "any" }
h fn
(x: Fn): Str { "fn" },
(x: Any): Str { "any" }
w fn
(x: Map): Str { "map" },
(x: Any): Str { "any" }
Email type { value: Str }
s "hi"
m {a: 1}
i 1
f (v) { v }
e Email({value: "a@b.com"})
[
    k("x"), k(s), k(1), k({a: 1}), k(m),
    k2("x"), k2(s), k2(1), k2({a: 1}), k2(m),
    u(1), u(1.5), u(i), u("s"),
    n(null), n("a"), n(1),
    h(f), h((v) { v }), h(1),
    w(m), w(e), w(s),
]"#;
        assert_same_with_and_without_jit(
            src,
            &strs(&[
                "any", "any", "any", "map", "map", //
                "any", "any", "any", "map", "map", //
                "num", "num", "num", "any", //
                "opt-str", "opt-str", "any", //
                "fn", "fn", "any", //
                "map", "map", "any",
            ]),
        );
    }

    /// A namespaced call runs the overload of its arity. It used to run the
    /// first overload declared, whatever its arity, when the argument types
    /// weren't known: `::hot::time/PlainDate(s)` returned today's date
    /// through `PlainDate()`, and a predicate calling it read the clock.
    #[test]
    fn namespaced_calls_run_the_overload_of_their_arity() {
        let src = r#"::lib ns
Stamp type { label: Str }
fn (): Stamp { Stamp({label: "none"}) },
(label: Str): Stamp { Stamp({label: label}) }
pick fn (flag: Bool, lazy other: Any): Any { if(flag, "skipped", do(other)) }

::t ns
::time ::hot::time
::l ::lib
Day type Str where is-ok(::hot::time/PlainDate(%))
dynamic fn (x: Any): Any { x }
date-of fn (s: Str): Any { ::time/PlainDate(s) }
label-of fn (s): Str { ::lib/Stamp(s).label }
probe fn (): Vec {
    date date-of("2024-12-25")
    [::time/year(date), ::time/month(date), ::time/day(date),
     is-err(date-of("nope")),
     label-of("given"), ::l/Stamp().label,
     Day(dynamic("2024-12-25")), is-err(Day(dynamic("x"))),
     ::l/pick(true, fail("evaluated"))]
}
probe()
probe()"#;
        assert_same_with_and_without_jit(
            src,
            &val!([2024, 12, 25, true, "given", "none", "2024-12-25", true, "skipped"]),
        );
    }

    /// A parameter or local binding shadows a function of the same name, for
    /// calls and references and whatever the declaration order. The compiler
    /// used to bind the name to a function registered before the body was
    /// compiled (a namespace or core function), so `before(x)` ignored the
    /// parameter while `after(x)` used it. A lazy parameter does not shadow.
    #[test]
    fn locals_shadow_functions_with_and_without_jit() {
        let src = r#"::t ns
before fn (x: Any): Int { 0 }
call-before fn (x: Int, before: Fn): Any { before(x) }
call-after fn (x: Int, after: Fn): Any { after(x) }
after fn (x: Any): Int { 0 }
local-call fn (x: Int): Int {
    before: Fn (v) { mul(v, 5) }
    before(x)
}
local-ref fn (xs: Vec): Vec {
    before: Fn (v) { mul(v, 5) }
    map(xs, before)
}
apply-first fn (xs: Vec, first: Fn): Any { first(xs) }
in-lambda fn (xs: Vec, before: Fn): Vec { map(xs, (v) { before(v) }) }
lazy-param fn (lazy before: Any): Int { before(7) }
[
    call-before(4, (v) { mul(v, 3) }),
    call-after(4, (v) { mul(v, 3) }),
    local-call(2),
    local-ref([1, 2]),
    apply-first([1, 2], (v) { "custom" }),
    in-lambda([1], (v) { add(v, 100) }),
    lazy-param(1),
    before(1),
]"#;
        assert_same_with_and_without_jit(
            src,
            &Val::vec(vec![
                Val::Int(12),
                Val::Int(12),
                Val::Int(10),
                Val::vec(vec![Val::Int(5), Val::Int(10)]),
                Val::from("custom"),
                Val::vec(vec![Val::Int(101)]),
                Val::Int(0),
                Val::Int(0),
            ]),
        );
    }

    /// `div` of two Ints is an Int when the quotient is whole, in compiled
    /// code as in the interpreter. The JIT used to always produce a Dec, so
    /// `eq(5, safe-divide(10, 2))` was false.
    #[test]
    fn int_division_matches_with_and_without_jit() {
        let src = r#"::t ns
direct fn (a: Int, b: Int): Int { div(a, b) }
in-branch fn (a: Int, b: Int): Any { if(eq(b, 0), 0, div(a, b)) }
safe-divide fn (a: Int, b: Int): Int {
    if(eq(b, 0), err("Division by zero"), ok(div(a, b)))
}
dec-div fn (a: Dec, b: Int): Dec { div(a, b) }
[
    Str(is-int(direct(10, 2))),
    Str(is-dec(direct(3, 2))),
    Str(is-int(in-branch(10, 2))),
    Str(is-dec(in-branch(3, 2))),
    Str(eq(5, safe-divide(10, 2))),
    Str(eq(10, mul(direct(20, 4), 2))),
    Str(is-dec(dec-div(4.0, 2))),
]"#;
        assert_same_with_and_without_jit(
            src,
            &strs(&["true", "true", "true", "true", "true", "true", "true"]),
        );
    }

    /// Calling a parameter or local binding by name (`f(x)` for `f: Fn`)
    /// calls that local in compiled code too. The JIT used to look the name
    /// up through the VM, which cannot see compiled locals (and found any
    /// unrelated function named `f` in another namespace instead).
    #[test]
    fn calls_through_local_fns_match_with_and_without_jit() {
        let src = r#"::t ns
apply-twice fn (x: Int, f: Fn): Int { f(f(x)) }
invoke fn (x: Int, f: Fn): Any { f(x) }
with-local fn (x: Int): Int {
    triple: Fn (v) { mul(v, 3) }
    triple(x)
}
sq %(mul(%, %))
[apply-twice(3, add(%, 2)), invoke(4, sq), invoke(4, (v) { mul(v, 3) }), with-local(5)]"#;
        assert_same_with_and_without_jit(
            src,
            &Val::vec(vec![Val::Int(7), Val::Int(16), Val::Int(12), Val::Int(15)]),
        );
    }

    /// A null argument fails at a `Str` parameter, called directly or from a
    /// caller typed `Any`, and passes at `Str?`. `Null -> Str` is for `Str(null)`
    /// and interpolation, which still give "".
    #[test]
    fn null_fails_at_a_str_parameter_with_and_without_jit() {
        let src = r#"::t ns
f fn (x: Str): Any { [is-type(x, Null), x] }
via-any fn (a: Any): Any { f(a) }
nullable fn (x: Str?): Any { x }
via-any("warm")
via-any("warm")
via-any("warm")
[is-err(via-any(null)), is-err(f(first([null]))), f("s"), nullable(null), Str(null), `[${null}]`]"#;
        assert_same_with_and_without_jit(
            src,
            &Val::vec(vec![
                Val::Bool(true),
                Val::Bool(true),
                Val::vec(vec![Val::Bool(false), Val::from("s")]),
                Val::Null,
                Val::from(""),
                Val::from("[]"),
            ]),
        );
    }

    /// A call by a name that reaches a value passes its arguments as values,
    /// even when a function of that name has lazy parameters: a parameter or
    /// local, a field of either, a piped call, and the namespace's own value.
    #[test]
    fn a_value_named_like_a_lazy_function_gets_values_with_and_without_jit() {
        let src = r#"::t ns
deferred fn (lazy x: Any): Any { "deferred" }
param-source fn (source): Any { source(null) }
param-assert fn (assert): Any { assert(null) }
param-assert-eq fn (assert-eq): Any { assert-eq(null, null) }
param-and fn (and): Any { and(null, null) }
param-or fn (or): Any { or(null, null) }
param-if fn (if): Any { if(null, null) }
param-deferred fn (deferred): Any { deferred(null) }
local-source fn (): Any {
    source (x: Str?) { "hit" }
    source(null)
}
field-of-param fn (source): Any { source.list(null) }
field-of-local fn (): Any {
    source {list: (x: Str?) { "hit" }}
    source.list(null)
}
piped fn (source): Any { null |> source() }
eager fn (source): Any {
    seen source(sub(1, 1))
    [seen]
}
one (x: Str?) { "hit" }
two (a: Str?, b: Str?) { "hit" }
int-arg (n: Int) { n }
[
    param-source(one), param-assert(one), param-assert-eq(two), param-and(two), param-or(two),
    param-if(two), param-deferred(one), local-source(), field-of-param({list: one}), field-of-local(),
    piped(one), eager(int-arg)
]"#;
        let mut expected = vec![Val::from("hit"); 11];
        expected.push(Val::vec(vec![Val::Int(0)]));
        assert_same_with_and_without_jit(src, &Val::vec(expected));
    }

    /// A namespace's own value or function of a lazy core function's name
    /// takes its arguments as values too.
    #[test]
    fn a_namespace_binding_named_like_a_lazy_core_function_gets_values() {
        let src = r#"::t ns
source (x: Str?) { "value" }
assert {check: (x: Str?) { "field" }}
assert-eq fn (a: Str?, b: Str?): Any { "function" }
[source(null), assert.check(null), assert-eq(null, null)]"#;
        assert_same_with_and_without_jit(
            src,
            &Val::vec(vec![
                Val::from("value"),
                Val::from("field"),
                Val::from("function"),
            ]),
        );
    }

    /// A function a namespace defines under a core function's name is what
    /// a bare call there reaches, whatever the call passes and wherever the
    /// function is written. A call the compiler couldn't bind to it (a
    /// spread, arguments for a rest parameter, a function defined further
    /// down) went by the bare name, which the runtime looks up core-first:
    /// it ran the core function when the arguments suited its direct path,
    /// and `if`, `and` and `or` were compiled inline.
    #[test]
    fn a_namespace_function_shadows_a_core_one_in_every_position() {
        let src = r#"::t ns
before fn (): Vec {
    [add(1, 2), 1 |> add(2), length([1, 2, 3]), if(true, 1, 2), and(true, 5)]
}
add fn (a: Any, b: Any): Str { "add" }
length fn (v: Any): Str { "length" }
if fn (...args: Any): Str { "if" }
and fn (...args: Any): Str { "and" }
mul fn (...xs: Any): Str { `mul ${::hot::coll/length(xs)}` }
pair [1, 2]
after fn (): Vec {
    [
        add(1, 2), add(...pair), mul(2, 3, 4), 2 |> mul(3, 4), mul(...pair),
        map([pair], (p) { add(...p) }), `${mul(1, 2, 3)}`, reduce(pair, add, 0),
        if(true, 1, 2), and(true, 5)
    ]
}
[before(), after(), ::hot::math/add(1, 2, 3), ::hot::bool/if(true, 1, 2)]"#;
        assert_same_with_and_without_jit(
            src,
            &Val::vec(vec![
                strs(&["add", "add", "length", "if", "and"]),
                Val::vec(vec![
                    Val::from("add"),
                    Val::from("add"),
                    Val::from("mul 3"),
                    Val::from("mul 3"),
                    Val::from("mul 2"),
                    strs(&["add"]),
                    Val::from("mul 3"),
                    Val::from("add"),
                    Val::from("if"),
                    Val::from("and"),
                ]),
                Val::Int(6),
                Val::Int(1),
            ]),
        );
    }

    /// The name is the namespace's function at every argument count, so a
    /// count it doesn't declare is an arity error that says so, never a call
    /// of the core function: from a spread, whose count only the run knows,
    /// and from a call of the function as a value. `call` and `apply` give
    /// the error as an Err, which `Str` consumes here.
    #[test]
    fn a_count_a_namespace_function_does_not_declare_is_an_arity_error() {
        for call in [
            "sub(...pair)",
            "map([pair], (p) { sub(...p) })",
            "`${sub(...pair)}`",
            "reduce(pair, sub, 10)",
            "apply(pair, sub)",
            "call(sub, pair)",
        ] {
            let src = format!(
                "::t ns\nsub fn (a: Any): Str {{ \"sub\" }},\n\
                 (a: Any, b: Any, c: Any): Str {{ \"sub\" }}\npair [1, 2]\nStr({call})"
            );
            for conf in [None, Some(crate::val!({"jit": {"threshold": 1}}))] {
                let label = if conf.is_some() { "jit" } else { "interpreter" };
                let error = compile_and_run_with_std_conf(&src, conf)
                    .expect_err("no `sub` takes two arguments");
                assert!(
                    error.contains("Function '::t/sub' expects 1 or 3 arguments, got 2"),
                    "{label} error for `{call}`: {error}"
                );
            }
        }
    }

    /// What full shadowing leaves alone: another namespace still reaches the
    /// core function, a var import is its target, and a project's own core
    /// function replaces hot-std's for every bare call.
    #[test]
    fn shadowing_a_core_function_stays_in_the_namespace_that_defines_it() {
        let src = r#"::lib ns
add fn (a: Any, b: Any): Str { "lib" }
concat meta {core: true} fn (a: Any): Str { "core" }

::other ns
others [add(1, 2, 3), add(1, 2), concat(5)]

::user ns
add ::lib/add
[add(1, 2), ::other/others]"#;
        assert_same_with_and_without_jit(
            src,
            &Val::vec(vec![
                Val::from("lib"),
                Val::vec(vec![Val::Int(6), Val::Int(3), Val::from("core")]),
            ]),
        );
    }

    /// Functions with lazy parameters still defer: the core ones, a
    /// namespace's own, an import, and one defined in the body, which a local
    /// binding of the name doesn't hide.
    #[test]
    fn functions_with_lazy_parameters_still_defer_with_and_without_jit() {
        let src = r#"::t ns
deferred fn (lazy x: Any): Any { "deferred" }
imported ::t/deferred
in-body fn (): Any {
    local-lazy fn (lazy x: Any): Any { "local" }
    local-lazy(fail("never runs"))
}
[
    deferred(fail("never runs")), imported(fail("never runs")), in-body(),
    or("first", fail("never runs")), and(false, fail("never runs"))
]"#;
        assert_same_with_and_without_jit(
            src,
            &Val::vec(vec![
                Val::from("deferred"),
                Val::from("deferred"),
                Val::from("local"),
                Val::from("first"),
                Val::Bool(false),
            ]),
        );
    }

    /// A primitive parameter rejects a value of another type at the call, in
    /// both tiers, whether or not the JIT has seen a good value first.
    #[test]
    fn primitive_parameters_reject_other_types_with_and_without_jit() {
        let src = r#"::t ns
int fn (x: Int): Any { x }
dec fn (x: Dec): Any { x }
str fn (x: Str): Any { x }
bool fn (x: Bool): Any { x }
mapped fn (x: Map): Any { x }
vector fn (x: Vec): Any { x }
bytes fn (x: Bytes): Any { 1 }
either fn (x: Int | Dec): Any { x }
maybe fn (x: Int?): Any { x }
strs fn (x: Vec<Str>): Any { length(x) }
any fn (json: Str): Any { from-json(json) }
warm fn (): Any {
    [int(1), dec(1.5), str("s"), bool(true), mapped({}), vector([]), either(1), maybe(1)]
}
warm()
warm()
warm()
[
    is-err(int(any("\"443\""))), is-err(int(any("443.5"))), is-err(int(any("true"))),
    is-err(dec(any("\"1.5\""))), is-err(str(any("443"))), is-err(bool(any("\"x\""))),
    is-err(mapped(any("[]"))), is-err(vector(any("{}"))), is-err(bytes(any("\"x\""))),
    is-err(either(any("\"x\""))), is-err(maybe(any("\"x\""))), is-err(int(any("null"))),
    is-err(str(any("null"))), is-err(mapped(any("null"))),
    maybe(any("null")), either(any("2.0")), strs(any("[1, 2]"))
]"#;
        let mut expected = vec![Val::Bool(true); 14];
        expected.push(Val::Null);
        expected.push(Val::Dec(fastnum::D256::from(2)));
        expected.push(Val::Int(2));
        assert_same_with_and_without_jit(src, &Val::vec(expected));
    }

    /// An `Int` becomes a `Dec` and a whole `Dec` an `Int`, as at a `where`
    /// parameter, directly and when a higher-order function makes the call.
    #[test]
    fn primitive_parameters_convert_exact_numbers_with_and_without_jit() {
        let src = r#"::t ns
int fn (x: Int): Any { [is-int(x), x] }
dec fn (x: Dec): Any { [is-dec(x), x] }
maybe fn (x: Dec?): Any { is-dec(x) }
any fn (json: Str): Any { from-json(json) }
int(1)
int(1)
dec(1.5)
dec(1.5)
[int(any("5.0")), dec(any("5")), maybe(any("5")), first(map(any("[5.0]"), int)), first(map(any("[5]"), dec))]"#;
        let int_pair = Val::vec(vec![Val::Bool(true), Val::Int(5)]);
        let dec_pair = Val::vec(vec![Val::Bool(true), Val::Dec(fastnum::D256::from(5))]);
        assert_same_with_and_without_jit(
            src,
            &Val::vec(vec![
                int_pair.clone(),
                dec_pair.clone(),
                Val::Bool(true),
                int_pair,
                dec_pair,
            ]),
        );
    }

    /// The check leaves user types alone, keeps a tagged value over an accepted
    /// kind, and doesn't read a lazy parameter or a `fn match` that takes a
    /// `Result`.
    #[test]
    fn primitive_checks_leave_other_annotations_with_and_without_jit() {
        let src = r#"::t ns
User type { id: Str }
Port type Int
user fn (x: User): Any { x }
mapped fn (x: Map): Any { 1 }
int fn (x: Int): Any { 1 }
deferred fn (lazy x: Int): Any { 1 }
kept fn match (x: Str): Any {
    Result.Err => { "err" }
    "a" => { "a" }
    _ => { "other" }
}
any fn (json: Str): Any { from-json(json) }
fails fn (): Str { err("bad") }
[user(any("\"x\"")), mapped(User({id: "a"})), int(Port(80)), deferred(any("\"not an int\"")), kept(fails()), kept("a")]"#;
        assert_same_with_and_without_jit(
            src,
            &Val::vec(vec![
                Val::from("x"),
                Val::Int(1),
                Val::Int(1),
                Val::Int(1),
                Val::from("err"),
                Val::from("a"),
            ]),
        );
    }

    /// A failure names the parameter, its function and everything a union
    /// accepts, and a variadic parameter's failure names the value's position.
    #[test]
    fn primitive_check_failures_describe_the_parameter() {
        for (call, expected) in [
            ("int(any(\"\\\"x\\\"\"))", "parameter `x` of `::t/int` expected Int, got Str"),
            ("either(any(\"\\\"x\\\"\"))", "parameter `x` of `::t/either` expected Int | Dec, got Str"),
            ("rest(1, any(\"\\\"x\\\"\"))", "parameter `xs` of `::t/rest` at `[1]` expected Int, got Str"),
        ] {
            let src = format!(
                "::t ns\nint fn (x: Int): Any {{ x }}\neither fn (x: Int | Dec): Any {{ x }}\nrest fn (...xs: Int): Any {{ xs }}\nany fn (json: Str): Any {{ from-json(json) }}\nadd({call}, 1)"
            );
            for conf in [
                crate::val!({"jit": {"threshold": 1}}),
                crate::val!({"jit": {"mode": "off"}}),
            ] {
                let error = compile_and_run_with_std_conf(&src, Some(conf.clone()))
                    .expect_err("the Err is consumed");
                assert!(error.contains(expected), "with {conf:?}: {error}");
            }
        }
    }

    /// Native self calls, self tail calls and fused pipelines check too: a
    /// compiled body can't assume a later call's argument matches the first.
    #[test]
    fn primitive_checks_cover_compiled_call_paths() {
        let src = r#"::t ns
to-any fn (x: Any): Any { x }
count fn (s: Str, n: Int): Any {
    if(eq(n, 0), s, count(to-any(n), sub(n, 1)))
}
doubled fn (x: Int): Int { mul(x, 2) }
big fn (x: Int): Bool { gt(x, 2) }
total fn (acc: Int, x: Int): Int { add(acc, x) }
pipeline fn (xs: Vec): Int {
    xs |> map(doubled) |> filter(big) |> reduce(total, 0)
}
good [1, 2, 3]
[pipeline(good), pipeline(good), pipeline(good), is-err(count("s", 1))]"#;
        assert_same_with_and_without_jit(
            src,
            &Val::vec(vec![
                Val::Int(10),
                Val::Int(10),
                Val::Int(10),
                Val::Bool(true),
            ]),
        );
        let bad = r#"::t ns
doubled fn (x: Int): Int { mul(x, 2) }
pipeline fn (xs: Vec): Any { xs |> map(doubled) |> reduce(add(%1, %2), 0) }
pipeline([1, 2, 3])
pipeline([1, 2, 3])
pipeline(from-json("[1, \"x\"]"))"#;
        for conf in [
            crate::val!({"jit": {"threshold": 1}}),
            crate::val!({"jit": {"mode": "off"}}),
        ] {
            let error = compile_and_run_with_std_conf(bad, Some(conf.clone()))
                .expect_err("the bad element fails");
            assert!(
                error.contains("parameter `x` of `::t/doubled` expected Int, got Str"),
                "with {conf:?}: {error}"
            );
        }
    }

    /// Overloads with a rest parameter dispatch on their arguments, whatever
    /// the number of them.
    #[test]
    fn variadic_overloads_dispatch_on_their_arguments_with_and_without_jit() {
        let src = r#"::t ns
join fn
(a: Int, ...rest: Int): Str { "ints" },
(a: Str, ...rest: Str): Str { "strs" },
(a: Vec, ...rest: Vec): Str { "vecs" }
[
    join(1), join("a"), join([]),
    join(1, 2, 3), join("a", "b", "c"), join([], [], []),
    concat("a", "b", "c", "d"), concat([1], [2], [3], [4]),
    concat("n: ", 42, ", ok: ", true), concat(1, ":", 2),
    slice([1, 2, 3], 1, 2), slice("abc", 1, 2), length([1, 2]), length("abc"),
    is-empty([]), is-empty(""), is-empty(null)
]"#;
        assert_same_with_and_without_jit(
            src,
            &Val::vec(vec![
                Val::from("ints"),
                Val::from("strs"),
                Val::from("vecs"),
                Val::from("ints"),
                Val::from("strs"),
                Val::from("vecs"),
                Val::from("abcd"),
                Val::vec(vec![Val::Int(1), Val::Int(2), Val::Int(3), Val::Int(4)]),
                Val::from("n: 42, ok: true"),
                Val::from("1:2"),
                Val::vec(vec![Val::Int(2)]),
                Val::from("b"),
                Val::Int(2),
                Val::Int(3),
                Val::Bool(true),
                Val::Bool(true),
                Val::Bool(true),
            ]),
        );
    }

    /// Implicit arrows fire the same way in both tiers: one involving a user
    /// type applies, a primitive to primitive one doesn't. One parameter
    /// without an arrow, such as a nullable one or a generic with a comma in
    /// its type, doesn't stop another parameter's arrow.
    #[test]
    fn implicit_arrows_match_with_and_without_jit() {
        let src = r#"::t ns
Tri type { s: Int }
Label type { s: Str }
Geom enum open { Dot }
Tri -> Geom.Tri
Label -> Str fn (l: Label): Str { l.s }
Str -> Label fn (s: Str): Label { Label({s: s}) }

kind fn match (g: Geom): Str {
    Geom.Tri => { "tri" }
    _ => { "other" }
}
take-str fn (x: Str): Any { x }
take-label fn (l: Label): Any { l.s }
typed-call fn (t: Tri): Str { kind(t) }
any-call fn (a: Any): Str { kind(a) }
any-str fn (a: Any): Any { take-str(a) }
any-label fn (a: Any): Any { take-label(a) }
through-map fn (t: Tri): Vec { map([t], kind) }
through-lambda fn (t: Tri): Str {
    call-kind (g: Geom) { kind(g) }
    call-kind(t)
}
beside-nullable fn (a: Str?, g: Geom): Str { kind(g) }
call-nullable fn (t: Tri): Str { beside-nullable("x", t) }
beside-generic fn (m: Map<Str, Int>, g: Geom, h: Geom): Str { kind(h) }
call-generic fn (t: Tri): Str { beside-generic({}, t, t) }
countdown fn cond (g: Geom, n: Int, t: Tri): Str {
    eq(n, 0) => { kind(g) }
    => {
        result countdown(t, sub(n, 1), t)
        result
    }
}
tail-countdown fn cond (g: Geom, n: Int, t: Tri): Str {
    eq(n, 0) => { kind(g) }
    => { tail-countdown(t, sub(n, 1), t) }
}
t Tri({s: 1})
run fn (): Vec {
    [
        typed-call(t), any-call(t),
        any-str(Label({s: "from-label"})), is-err(any-str(5)), is-err(any-str(true)),
        any-label("from-str"),
        call-nullable(t), call-generic(t),
        countdown(Geom.Dot, 2, t), tail-countdown(Geom.Dot, 2, t),
        through-map(t), through-lambda(t)
    ]
}
run()
run()
run()"#;
        assert_same_with_and_without_jit(
            src,
            &Val::vec(vec![
                Val::from("tri"),
                Val::from("tri"),
                Val::from("from-label"),
                Val::Bool(true),
                Val::Bool(true),
                Val::from("from-str"),
                Val::from("tri"),
                Val::from("tri"),
                Val::from("tri"),
                Val::from("tri"),
                strs(&["tri"]),
                Val::from("tri"),
            ]),
        );
    }

    /// `All<Vec>` and `All<Map>` serial bodies collect their bindings, and an
    /// `All<Vec>` parallel flow collects values, in compiled code too. The JIT
    /// returned `[]` / `{}` for serial bodies and keyed a Vec by name.
    #[test]
    fn collecting_serial_and_parallel_bodies_match_with_and_without_jit() {
        let src = r#"::t ns
all-vec fn (): All<Vec> {
    a 1
    b 2
    c 3
}
all-map fn (): All<Map> {
    a 1
    b 2
}
par-vec fn (n: Int): Vec {
    data: All<Vec> parallel {
        a add(n, 1)
        b mul(n, 2)
    }
    data
}
ser-map fn (n: Int): Map {
    data: All<Map> serial {
        a add(n, 1)
        b mul(n, 2)
    }
    data
}
[all-vec(), all-map(), par-vec(3), ser-map(3)]"#;
        assert_same_with_and_without_jit(
            src,
            &Val::vec(vec![
                Val::vec(vec![Val::Int(1), Val::Int(2), Val::Int(3)]),
                crate::val!({"a": 1, "b": 2}),
                Val::vec(vec![Val::Int(4), Val::Int(6)]),
                crate::val!({"a": 4, "b": 6}),
            ]),
        );
    }

    /// A collecting flow holds only its own bindings. A function or lambda
    /// called inside it binds its checked parameters and locals in its own
    /// frame: the interpreter added `r`, `k`, `z` and `w` to the caller's map.
    #[test]
    fn calls_add_nothing_to_a_callers_collected_flow() {
        let src = r#"::t ns
Refined type { n: Int where gt(%, 0) }
read-refined fn (r: Refined): Int { r.n }
read-positive fn (k: Int where gt(%, 0)): Int { k }
read-local fn (q: Int): Int {
    z add(q, 1)
    z
}
calls-refined fn serial (x: Refined): All<Map> {
    y read-refined(x)
    status y
}
calls-positive fn serial (x: Int): All<Map> {
    y read-positive(x)
    status y
}
calls-local fn (x: Int): All<Map> {
    y read-local(x)
    status y
}
calls-lambda fn (xs: Vec): All<Map> {
    doubled map(xs, (v) {
        w mul(v, 2)
        w
    })
    n length(doubled)
}
calls-positive-vec fn serial (x: Int): All<Vec> {
    y read-positive(x)
    status y
}
calls-in-parallel fn parallel (x: Int): All<Map> {
    a read-positive(x)
    b read-local(x)
}
[
    keys(calls-refined(Refined(n: 1))),
    keys(calls-positive(1)),
    keys(calls-local(1)),
    calls-lambda([1, 2]),
    calls-positive-vec(1),
    calls-in-parallel(1),
]"#;
        assert_same_with_and_without_jit(
            src,
            &crate::val!([
                ["y", "status"],
                ["y", "status"],
                ["y", "status"],
                {"doubled": [2, 4], "n": 2},
                [1, 1],
                {"a": 1, "b": 2},
            ]),
        );
    }

    /// `cond` and `match` collect only the first matching arm under
    /// `All<Vec>` or `All<Map>`, in compiled code too. Compiled code ran on
    /// into the later arms, so `match 1 { 1 => ... _ => ... }` gave both.
    #[test]
    fn collecting_cond_and_match_stop_at_the_first_match() {
        let src = r#"::t ns
first-vec fn (x: Int): Vec {
    v: All<Vec> match x {
        1 => { `one ${x}` }
        2 => { {two: x} }
        _ => { "other" }
    }
    v
}
first-map fn (x: Int): Map {
    v: All<Map> match x {
        1 => { `one ${x}` }
        _ => { "other" }
    }
    v
}
first-cond fn (x: Int): Vec {
    label `n${x}`
    v: All<Vec> cond {
        gt(x, 10) => { concat(label, " big") }
        gt(x, 0) => { concat(label, " positive") }
        => { concat(label, " other") }
    }
    v
}
body-match fn (x: Int): All<Vec> {
    match x {
        1 => { "one" }
        _ => { "other" }
    }
}
[
    map(range(0, 4), first-vec),
    first-map(1),
    first-map(5),
    map([20, 3, -1], first-cond),
    [body-match(1), body-match(2)],
]"#;
        assert_same_with_and_without_jit(
            src,
            &crate::val!([
                [["other"], ["one 1"], [{"two": 2}], ["other"]],
                {"1": "one 1"},
                {"_": "other"},
                [["n20 big"], ["n3 positive"], ["n-1 other"]],
                [["one"], ["other"]],
            ]),
        );
    }

    /// In a flow function's body, a line that pipes a name (`x |> add(1)`,
    /// `st.a |> add(1)`) is an expression, not a binding of that name. It
    /// was a parse error ("Expected value") after the name.
    #[test]
    fn flow_body_line_can_pipe_a_name() {
        let src = r#"::t ns
inc fn serial (x: Int): Int { x |> add(1) }
both fn serial (x: Int): All<Vec> {
    a x
    a |> add(1)
}
field fn serial (x: Int): Int {
    st {a: x}
    st.a |> mul(3)
}
fan fn parallel (x: Int): All<Vec> {
    x |> add(1)
    x |> mul(3)
}
[inc(1), both(1), field(2), fan(2)]"#;
        assert_same_with_and_without_jit(src, &crate::val!([2, [1, 2], 6, [3, 6]]));
    }

    /// `All<Map>` on a pipe keys each stage by position, with keys that show
    /// when the map is printed. They were `$pipe_0`, ..., which read as type
    /// tags and printed as `{}`, and compiled code keyed every stage
    /// `$pipe_0`, keeping only the last.
    #[test]
    fn pipe_all_map_keys_every_stage() {
        let src = r#"::t ns
stages fn (x: Int): Map {
    m: All<Map> x |> add(2) |> mul(3)
    m
}
staged fn (x: Int): All<Map> { x |> add(1) }
[map([5, 6], stages), Str(stages(5)), staged(1)]"#;
        assert_same_with_and_without_jit(
            src,
            &crate::val!([
                [
                    {"pipe_0": 5, "pipe_1": 7, "pipe_2": 21},
                    {"pipe_0": 6, "pipe_1": 8, "pipe_2": 24},
                ],
                "{pipe_0: 5, pipe_1: 7, pipe_2: 21}",
                {"pipe_0": 1, "pipe_1": 2},
            ]),
        );
    }

    /// A plain `fn` body that is one flow takes an `All` return annotation
    /// on that flow, as a binding of it does: a pipe collects its stages.
    /// The annotation used to shape the implicit serial body, which binds
    /// nothing, so these returned `[]`.
    #[test]
    fn single_flow_fn_body_takes_the_all_annotation() {
        let src = r#"::t ns
pipe-trace fn (x: Int): All<Vec> { x |> add(1) |> mul(2) |> sub(3) }
pipe-lines fn (x: Int): All<Vec> {
    x
        |> add(1)
        |> mul(2)
}
checks fn (x: Int): All<Vec> {
    cond-all {
        gt(x, 0) => a { "positive" }
        gt(x, 10) => b { "big" }
        => c { "any" }
    }
}
both fn (x: Int): All<Vec> {
    parallel {
        a add(x, 1)
        b add(x, 2)
    }
}
both-named fn (x: Int): All {
    parallel {
        a add(x, 1)
        b add(x, 2)
    }
}
bindings fn (x: Int): All<Vec> {
    a x
    x |> add(1)
}
[pipe-trace(5), pipe-lines(1), checks(5), both(1), both-named(1), bindings(1)]"#;
        assert_same_with_and_without_jit(
            src,
            &crate::val!([
                [5, 6, 12, 9],
                [1, 2, 4],
                ["positive", "any"],
                [2, 3],
                {"a": 2, "b": 3},
                [1],
            ]),
        );
    }

    /// A `fail()` inside a `pmap` callback stays a halt when the caller is
    /// compiled, so containment returns the worker's `Failure`. The JIT
    /// boundary used to clear the re-raised halt and pass on a plain error
    /// string instead.
    #[test]
    fn pmap_halt_is_contained_with_and_without_jit() {
        let src = r#"::t ns
pmap-halt fn (): Vec<Int> {
    inputs ::hot::coll/map(range(1, 41), (x: Int) { x })
    ::hot::coll/pmap(inputs, (x: Int) {
        cond {
            eq(x, 7) => { fail("pmap boom on 7") }
            => { mul(x, 10) }
        }
    })
}
attempt ::hot::internal::exec/contain(pmap-halt, [])
failure if-err(attempt, (failure) { failure })
[Str(is-err(attempt)), failure.msg]"#;
        assert_same_with_and_without_jit(src, &strs(&["true", "pmap boom on 7"]));
    }

    /// Compiled `match-all` and `cond-all` flows build their result maps with
    /// the same branch keys as the interpreter. The JIT used to keep the
    /// compiler's internal `\0c<id>` suffix, so `get(result, "Critter.Bird")`
    /// found nothing.
    #[test]
    fn collect_all_map_keys_match_with_and_without_jit() {
        let src = r#"::t ns
Critter enum open {
    Dog,
    Cat
}
Avian type {
    species: Str,
    wingspan: Dec
}
Avian -> Critter.Bird
categorize fn match-all (a: Critter): All<Map> {
    Critter.Bird => { "flies" }
    Critter.Dog => { "walks" }
}
sizes fn cond-all (n: Int): All<Map> {
    gt(n, 0) => positive { "positive" }
    gt(n, 10) => big { "big" }
}
[
    keys(categorize(Critter.Bird({species: "Eagle", wingspan: 2.1}))),
    keys(categorize(Critter.Dog)),
    keys(sizes(20)),
]"#;
        assert_same_with_and_without_jit(
            src,
            &Val::vec(vec![
                strs(&["Critter.Bird"]),
                strs(&["Critter.Dog"]),
                strs(&["positive", "big"]),
            ]),
        );
    }

    /// Core types keep their conversion constructors: a Map argument is not
    /// routed to a default Map constructor. `Map` is qualified because hot-std
    /// also defines a core `::hot::store/Map` type.
    #[test]
    fn core_type_constructors_still_convert_map_args() {
        let src = r#"::t ns
m {a: 1}
[Str(m), to-json(::hot::type/Map(m)), to-json(Vec(m)), Str(is-err(Int(m))), Str(is-err(Uuid(m)))]"#;
        assert_same_with_and_without_jit(
            src,
            &strs(&["{a: 1}", r#"{"a":1}"#, r#"[["a",1]]"#, "true", "true"]),
        );
    }

    #[test]
    fn named_arguments_build_records_and_variants() {
        let src = r#"::t ns
User type { name: Str, email: Str, age: Int? }
Circle type { radius: Dec }
Shape enum { Circle(Circle), Dot }
Bird type { species: Str }
Animal enum open { Dog }
Bird -> Animal.Bird
Handler type { on-value: Fn }
Address type { city: Str }
Person type { name: Str, address: Address }
Window type { start: Int, finish: Int } where lte(%.start, %.finish)

probe fn (): Vec {
    a User(name: "Ada", email: "ada@example.com")
    b User({name: "Ada", email: "ada@example.com"})
    c User(
        age: 30,
        email: "bo@example.com",
        name: "Bo",
    )
    circle Shape.Circle(radius: 2.5)
    bird Animal.Bird(species: "Eagle")
    handler Handler(on-value: add(%, 1))
    on-value handler.on-value
    person Person(name: "Cy", address: {city: "Paris"})
    qualified ::t/User(name: "Di", email: "di@example.com")
    ::here ::t
    aliased ::here/User(name: "Ev", email: "ev@example.com")
    Local type { n: Int }
    local Local(n: 7)
    names map(["x", "y"], User(name: %, email: "e@example.com")) |> map(%.name)
    [eq(a, b), is-type(a, User), a.age, c.age, c.name,
     eq(circle.radius, 2.5), is-type(circle, Shape), bird.species, on-value(1),
     is-type(person.address, Address), person.address.city, qualified.name, local.n,
     names, is-err(Window(start: 5, finish: add(0, 1))), aliased.name]
}
probe()
probe()"#;
        assert_same_with_and_without_jit(
            src,
            &crate::val!([
                true,
                true,
                null,
                30,
                "Bo",
                true,
                true,
                "Eagle",
                2,
                true,
                "Paris",
                "Di",
                7,
                ["x", "y"],
                true,
                "Ev"
            ]),
        );
    }

    /// An enum from another namespace can be named in full, as
    /// `::geo/Shape.Circle`, or through a namespace alias, without importing
    /// it: to construct a variant with a Map or named arguments, as a unit
    /// variant's value, in `match`, bound to a name, and as a variant's
    /// payload type (`Ring(::geo/Round)`). A unit variant bound at the top of
    /// a namespace is its value; a variant with a payload is its constructor.
    #[test]
    fn qualified_enum_variants_construct_and_match() {
        let src = r#"::geo ns
Circle type { radius: Dec }
Shape enum { Circle(Circle), Dot }
Round type { radius: Dec }
Bird type { species: Str }
Animal enum open { Dog }
Bird -> Animal.Bird

::geo::forms ns
::gt ::geo
Form enum { Ring(::geo/Round), Disk(::gt/Round), Flat }

::t ns
::g ::geo
::f ::geo::forms
Nothing ::geo/Shape.Dot
Round ::geo/Shape.Circle

describe fn (s: ::geo/Shape): Str {
    match s {
        ::geo/Shape.Circle => { `circle ${s.radius}` }
        ::geo/Shape.Dot => { "dot" }
    }
}

probe fn (): Vec {
    mapped ::geo/Shape.Circle({radius: 1.0})
    named ::g/Shape.Circle(radius: 2.0)
    dot ::geo/Shape.Dot
    make ::geo/Shape.Circle
    [mapped.radius, named.radius, is-type(named, ::geo/Shape),
     is-type(dot, ::geo/Shape), eq(dot, ::g/Shape.Dot), eq(dot, Nothing),
     describe(named), describe(dot), describe(Nothing),
     make({radius: 3.0}).radius, Round({radius: 4.0}).radius,
     ::geo/Animal.Bird(species: "Eagle").species, is-type(::geo/Animal.Dog, ::geo/Animal),
     ::f/Form.Ring(radius: 5.0).radius, ::geo::forms/Form.Disk({radius: 6.0}).radius,
     is-type(::f/Form.Flat, ::f/Form)]
}
probe()
probe()"#;
        assert_same_with_and_without_jit(
            src,
            &val!([
                1.0, 2.0, true, true, true, true, "circle 2.0", "dot", "dot", 3.0, 4.0, "Eagle",
                true, 5.0, 6.0, true
            ]),
        );
    }

    /// A variant's payload can be any type expression. Its data is checked as
    /// a record field of that type would be: `Vec<Ask>` builds each item as
    /// an `Ask` and fails on an item that isn't one.
    #[test]
    fn enum_variants_carry_type_expression_payloads() {
        let src = r#"::t ns
Ask type { key: Str }
Status enum { One(Ask), Many(Vec<Ask>), Counts(Map<Str, Int>), Maybe(Ask?), Either(Ask | Str), Done }
Steps type
  | Each(Vec<Ask>)
  | Stop

describe fn match (s: Status): Str {
    Status.One => { "one" }
    Status.Many => { "many" }
    Status.Counts => { "counts" }
    Status.Maybe => { "maybe" }
    Status.Either => { "either" }
    Status.Done => { "done" }
}

probe fn (): Vec {
    many Status.Many([Ask(key: "a"), {key: "b"}])
    [is-type(many, Status), describe(many), map(untype(many).Many, %.key),
     is-err(Status.Many([{nope: 1}])),
     get(untype(Status.Counts({a: 1})).Counts, "a"), describe(Status.Counts({a: 1})),
     is-type(Status.Maybe(null), Status), Status.Maybe({key: "c"}).key,
     untype(Status.Either("s")).Either, Status.Either(Ask(key: "d")).key,
     map(untype(Steps.Each([{key: "e"}])).Each, %.key)]
}
probe()
probe()"#;
        assert_same_with_and_without_jit(
            src,
            &val!([
                true,
                "many",
                ["a", "b"],
                true,
                1,
                "counts",
                true,
                "c",
                "s",
                "d",
                ["e"]
            ]),
        );
    }

    /// A refinement or literal union as an enum payload, named or an inline
    /// `where`, checks the payload as a record field of that type would.
    #[test]
    fn enum_payloads_check_their_refinements() {
        let src = r#"::t ns
Positive type Int where gt(%, 0)
Fruit type "apple" | "banana"
Due enum { Hours(Positive), Days(Int where gt(%, 0)), Pick(Fruit), Many(Vec<Positive>) }
dynamic fn (x: Any): Any { x }
probe fn (): Vec {
    [is-err(Due.Hours(dynamic(0))), untype(Due.Hours(dynamic(2))).Hours,
     is-err(Due.Days(dynamic(-1))), untype(Due.Days(dynamic(3))).Days,
     is-err(Due.Pick(dynamic("pear"))), untype(Due.Pick(dynamic("apple"))).Pick,
     is-err(Due.Many(dynamic([1, 0]))), untype(Due.Many(dynamic([1, 2]))).Many]
}
probe()
probe()"#;
        assert_same_with_and_without_jit(
            src,
            &val!([true, 2, true, 3, true, "apple", true, [1, 2]]),
        );
    }

    /// A record field or enum payload whose type declares a constructor for
    /// the value's type builds through it, as a call would: a time type
    /// parses a Str, and a bad Str is an Err. A field used to tag the Str
    /// as it was, so `found-at: "nonsense"` passed and a ZonedDateTime field
    /// read as 1970. A constructor that doesn't convert (`Uuid(7)` makes a
    /// new id) is not called on the value.
    #[test]
    fn typed_fields_build_through_the_constructor_for_their_value() {
        let src = r#"::t ns
::time ::hot::time
Form type { found-at: ::time/PlainDate, seen: ::time/PlainDate?, days: Vec<::time/PlainDate> }
Policy type { effective: ::time/ZonedDateTime }
Found enum { At(::time/PlainDate) }
Keyed type { id: Uuid }
dynamic fn (x: Any): Any { x }
probe fn (): Vec {
    form Form({found-at: dynamic("2026-01-02"), seen: null, days: ["2026-01-03"]})
    named Form(found-at: "2026-02-03", seen: "2026-02-04", days: [])
    policy Policy({effective: dynamic("2027-01-01T05:00:00Z[UTC]")})
    id Uuid(7)
    [is-type(form.found-at, ::time/PlainDate), Str(form.found-at), is-null(form.seen),
     map(form.days, Str(%)), Str(named.seen),
     ::time/epoch-millis(::time/to-instant(policy.effective)),
     is-err(Form({found-at: dynamic("nonsense"), seen: null, days: []})),
     is-err(Form({found-at: "2026-01-02", seen: dynamic("nope"), days: []})),
     is-err(Form({found-at: "2026-01-02", seen: null, days: dynamic(["nope"])})),
     is-err(Policy({effective: dynamic("2027-01-01")})),
     get(untype(Found.At(dynamic("2026-05-06"))).At, "day"),
     is-err(Found.At(dynamic("nope"))),
     eq(Str(Keyed({id: id}).id), Str(id))]
}
probe()
probe()"#;
        assert_same_with_and_without_jit(
            src,
            &val!([
                true,
                "2026-01-02",
                true,
                ["2026-01-03"],
                "2026-02-04",
                1_798_779_600_000_i64,
                true,
                true,
                true,
                true,
                6,
                true,
                true
            ]),
        );
    }

    /// An arrow may name its enum by a namespace alias or in full. The
    /// checker used to read `::k/Kind.Extra` as a type of its own, so the
    /// arrow failed with "Implementation body returns ::geo/Kind, but should
    /// return ::geo/Kind.Extra", and the compiler did not resolve the alias,
    /// so no constructor was emitted for the variant.
    #[test]
    fn arrows_name_their_enum_by_alias_or_in_full() {
        let src = r#"::geo ns
Kind enum open { A }

::ext ns
::k ::geo
Extra type { n: Int }
Extra -> ::k/Kind.Extra
Full type { s: Str }
Full -> ::geo/Kind.Full

::t ns
::k ::geo
label fn match (x: ::k/Kind): Str {
    ::k/Kind.A => { "a" }
    ::k/Kind.Extra => { Str(x.n) }
    ::k/Kind.Full => { x.s }
    _ => { "other" }
}
[label(::k/Kind.Extra({n: 2})), label(::geo/Kind.Full(s: "f")), label(::k/Kind.A)]"#;
        let expected = strs(&["2", "f", "a"]);
        for conf in [None, Some(val!({"jit": {"threshold": 1}}))] {
            let out = compile_and_run_project_with_std_conf(src, conf)
                .unwrap_or_else(|e| panic!("run failed: {e}"));
            assert_eq!(out, expected);
        }
    }

    /// Two namespaces may each declare a same-named type and an arrow to it
    /// from one source. Each arrow answers for its own target, whether called
    /// as a constructor or implicitly at a parameter, and whichever namespace
    /// loads last. The registry used to key targets by short name, so the last
    /// arrow declared ran for both, and a redacting arrow never ran.
    #[test]
    fn same_named_arrow_targets_keep_to_their_namespaces() {
        let src = r#"::src ns
Payload type { secret: Str }
Tri type { s: Int }

::a ns
Payload ::src/Payload
Tri ::src/Tri
Fail type { from: Str }
Geom enum open { Dot }
Payload -> Fail fn (p: Payload): Fail { Fail({from: "a"}) }
Tri -> Geom.Tri
build fn (p: Any): Any { Fail(p) }
take fn (f: Fail): Any { f.from }
through-any fn (x: Any): Any { take(x) }
shape fn match (g: Geom): Str {
    Geom.Tri => { "a tri" }
    _ => { "a other" }
}
shape-any fn (x: Any): Str { shape(x) }

::b ns
Payload ::src/Payload
Tri ::src/Tri
Fail type { from: Str }
Geom enum open { Dot }
Payload -> Fail fn (p: Payload): Fail { Fail({from: "b"}) }
Tri -> Geom.Tri
build fn (p: Any): Any { Fail(p) }
take fn (f: Fail): Any { f.from }
through-any fn (x: Any): Any { take(x) }
shape fn match (g: Geom): Str {
    Geom.Tri => { "b tri" }
    _ => { "b other" }
}
shape-any fn (x: Any): Str { shape(x) }

::imports ns
Fail ::a/Fail
Other ::b/Fail
take fn (f: Fail): Any { f.from }
take-other fn (f: Other): Any { f.from }
through-any fn (x: Any): Any { take(x) }
through-any-other fn (x: Any): Any { take-other(x) }

::t ns
p ::src/Payload({secret: "s"})
t ::src/Tri({s: 1})
run fn (): Vec {
    [
        ::a/build(p).from, ::b/build(p).from,
        ::a/through-any(p), ::b/through-any(p),
        ::a/shape-any(t), ::b/shape-any(t),
        ::imports/through-any(p), ::imports/through-any-other(p),
        is-type(::a/build(p), ::a/Fail), is-type(::b/build(p), ::b/Fail),
        is-type(::a/build(p), ::b/Fail)
    ]
}
run()
run()
run()"#;
        let expected = Val::vec(vec![
            Val::from("a"),
            Val::from("b"),
            Val::from("a"),
            Val::from("b"),
            Val::from("a tri"),
            Val::from("b tri"),
            Val::from("a"),
            Val::from("b"),
            Val::Bool(true),
            Val::Bool(true),
            Val::Bool(false),
        ]);
        for conf in [None, Some(val!({"jit": {"threshold": 1}}))] {
            let out = compile_and_run_project_with_std_conf(src, conf)
                .unwrap_or_else(|e| panic!("run failed: {e}"));
            assert_eq!(out, expected);
        }
    }

    /// A parameter's type written in full, through a namespace alias, or by a
    /// namespace that only imports it gets the implicit arrow as a short name
    /// does, and same-named targets stay apart. The signature lookup read a
    /// slash in the type as the end of the function's name, and the alias
    /// existed only at compile time, so the function received the value
    /// unconverted.
    #[test]
    fn qualified_and_aliased_parameter_types_get_the_implicit_arrow() {
        let src = r#"::src ns
Payload type { secret: Str }

::b::api ns
Payload ::src/Payload
E1 type { from: Str }
Kind enum open { Plain }
Payload -> E1 fn (p: Payload): E1 { E1({from: "b"}) }
Payload -> Kind.Wrapped

::other ns
Payload ::src/Payload
E1 type { from: Str }
Payload -> E1 fn (p: Payload): E1 { E1({from: "other"}) }

::reexport ns
E1 ::b::api/E1

::c ns
::alias ::b::api
::second ::other
::again ::reexport
take-qualified fn (x: ::b::api/E1): Any { x.from }
take-alias fn (x: ::alias/E1): Any { x.from }
take-second fn (x: ::second/E1): Any { x.from }
take-reexport fn (x: ::reexport/E1): Any { x.from }
take-alias-reexport fn (x: ::again/E1): Any { x.from }
take-pair fn (n: Int, x: ::alias/E1, s: Str): Any { `${n} ${x.from} ${s}` }
take-enum fn match (x: ::alias/Kind): Str {
    ::alias/Kind.Wrapped => { "wrapped" }
    _ => { "other" }
}
take-nested fn (x: ::alias/E1): Any {
    inner fn (y: ::alias/E1): Any { y.from }
    inner(x)
}
qualified-any fn (x: Any): Any { take-qualified(x) }
alias-any fn (x: Any): Any { take-alias(x) }
second-any fn (x: Any): Any { take-second(x) }
reexport-any fn (x: Any): Any { take-reexport(x) }
alias-reexport-any fn (x: Any): Any { take-alias-reexport(x) }
pair-any fn (x: Any): Any { take-pair(1, x, "s") }
enum-any fn (x: Any): Any { take-enum(x) }
nested-any fn (x: Any): Any { take-nested(x) }

::t ns
p ::src/Payload({secret: "s"})
already ::b::api/E1({from: "kept"})
run fn (): Vec {
    [
        ::c/qualified-any(p), ::c/alias-any(p), ::c/second-any(p),
        ::c/reexport-any(p), ::c/alias-reexport-any(p),
        ::c/pair-any(p), ::c/enum-any(p), ::c/nested-any(p),
        ::c/qualified-any(already), ::c/alias-any(already)
    ]
}
run()
run()
run()"#;
        let expected = strs(&[
            "b", "b", "other", "b", "b", "1 b s", "wrapped", "b", "kept", "kept",
        ]);
        for conf in [None, Some(val!({"jit": {"threshold": 1}}))] {
            let out = compile_and_run_project_with_std_conf(src, conf)
                .unwrap_or_else(|e| panic!("run failed: {e}"));
            assert_eq!(out, expected);
        }
    }

    /// Runtime overload dispatch can pick a sibling whose custom parameter type
    /// is an arrow's target, and that sibling gets the converted value as a
    /// lone function does, whichever overload is declared last and however the
    /// type is written. A sibling that declares the argument's own type still
    /// takes it unconverted. Dispatch used to skip coercion altogether.
    #[test]
    fn dispatched_overloads_get_the_implicit_arrow() {
        let src = r#"::src ns
Payload type { secret: Str }

::b ns
Payload ::src/Payload
E1 type { from: Str }
Payload -> E1 fn (p: Payload): E1 { E1({from: "arrow"}) }

::c ns
::alias ::b
::payloads ::src
E1 ::b/E1
Payload ::src/Payload
arrow-first fn
(x: E1): Any { x.from },
(x: Str): Any { "str" }
arrow-last fn
(x: Str): Any { "str" },
(x: E1): Any { x.from }
qualified fn
(x: ::b/E1): Any { x.from },
(x: Str): Any { "str" }
aliased fn
(x: ::alias/E1): Any { x.from },
(x: Str): Any { "str" }
two-args fn
(n: Int, x: ::alias/E1): Any { `${n} ${x.from}` },
(n: Int, x: Str): Any { "str" }
own-type-first fn
(x: Payload): Any { "own" },
(x: E1): Any { x.from },
(x: Str): Any { "str" }
own-type-qualified fn
(x: ::payloads/Payload): Any { "own" },
(x: E1): Any { x.from },
(x: Str): Any { "str" }
tail fn
(x: ::alias/E1): Any { x.from },
(x: Vec): Any { tail(first(x)) }
apply-all fn (x: Any): Vec {
    [
        arrow-first(x), arrow-last(x), qualified(x), aliased(x),
        two-args(1, x), own-type-first(x), own-type-qualified(x)
    ]
}
tail-any fn (x: Any): Any { tail(x) }

::t ns
p ::src/Payload({secret: "s"})
already ::b/E1({from: "kept"})
run fn (): Vec {
    with-payload ::c/apply-all(p)
    with-str ::c/apply-all("text")
    [
        ...with-payload,
        ...with-str,
        ::c/arrow-first(already), ::c/aliased(already),
        ::c/tail-any([p])
    ]
}
run()
run()
run()"#;
        let expected = strs(&[
            "arrow", "arrow", "arrow", "arrow", "1 arrow", "own", "own",
            "str", "str", "str", "str", "str", "str", "str",
            "kept", "kept",
            "arrow",
        ]);
        for conf in [None, Some(val!({"jit": {"threshold": 1}}))] {
            let out = compile_and_run_project_with_std_conf(src, conf)
                .unwrap_or_else(|e| panic!("run failed: {e}"));
            assert_eq!(out, expected);
        }
    }

    /// A parameter type can name one variant, as `Kind.Plain` or `::a/Kind.Plain`,
    /// through an alias or a re-export too. Overloads dispatch on it, a sibling
    /// declaring the enum takes the other variants, and an arrow to the variant
    /// runs. Same-named enums in two namespaces stay apart.
    #[test]
    fn parameter_types_can_name_an_enum_variant() {
        let src = r#"::a ns
Inner type { text: Str }
Kind enum open { Plain, Other, Wrapped(Inner) }
Source type { text: Str }
Source -> Kind.Sourced fn (s: Source): Kind { Kind.Sourced(Source({text: `from ${s.text}`})) }
short fn
(x: Kind.Plain): Any { "plain" },
(x: Kind.Wrapped): Any { `wrapped ${x.text}` },
(x: Kind): Any { "kind" }
returns fn (): Kind.Plain { Kind.Plain }
Holder type { kind: Kind.Plain }

::b ns
Kind enum { Plain, Other }

::reexport ns
Kind ::a/Kind

::c ns
::alias ::a
::other ::b
qualified fn
(x: ::a/Kind.Plain): Any { "a plain" },
(x: ::b/Kind.Plain): Any { "b plain" },
(x: ::alias/Kind.Wrapped): Any { `a wrapped ${x.text}` },
(x: ::reexport/Kind.Other): Any { "a other" },
(x: ::other/Kind.Other): Any { "b other" }
variant-first fn
(x: ::a/Kind.Plain): Any { "plain" },
(x: ::a/Kind): Any { "kind" }
enum-first fn
(x: ::alias/Kind): Any { "kind" },
(x: ::alias/Kind.Plain): Any { "plain" }
nullable fn (x: ::a/Kind.Plain?): Any { if(is-null(x), "none", "plain") }
either fn (x: ::a/Kind.Plain | ::a/Kind.Other): Any { "either" }
lone fn (x: ::a/Kind.Plain): Any { "lone" }
arrow-target fn (x: ::a/Kind.Sourced): Any { `sourced ${x.text}` }
hold fn (x: Any): Any { x }

::t ns
run fn (): Vec {
    plain ::c/hold(::a/Kind.Plain)
    wrapped ::c/hold(::a/Kind.Wrapped({text: "w"}))
    other ::c/hold(::a/Kind.Other)
    [
        ::a/short(plain), ::a/short(wrapped), ::a/short(other),
        ::c/qualified(plain), ::c/qualified(::c/hold(::b/Kind.Plain)),
        ::c/qualified(wrapped), ::c/qualified(other),
        ::c/qualified(::c/hold(::b/Kind.Other)),
        ::c/qualified(::a/Kind.Plain), ::c/qualified(::b/Kind.Other), ::a/short(::a/Kind.Other),
        ::c/variant-first(plain), ::c/variant-first(other),
        ::c/enum-first(plain), ::c/enum-first(other),
        ::c/nullable(plain), ::c/nullable(null), ::c/either(other), ::c/lone(plain),
        ::c/arrow-target(::c/hold(::a/Source({text: "s"}))),
        first(map([wrapped], ::a/short)), first(map([plain], ::c/qualified)),
        is-type(::a/returns(), ::a/Kind),
        is-type(::a/Holder(kind: ::a/Kind.Plain).kind, ::a/Kind)
    ]
}
run()
run()
run()"#;
        let expected = Val::vec(vec![
            Val::from("plain"),
            Val::from("wrapped w"),
            Val::from("kind"),
            Val::from("a plain"),
            Val::from("b plain"),
            Val::from("a wrapped w"),
            Val::from("a other"),
            Val::from("b other"),
            Val::from("a plain"),
            Val::from("b other"),
            Val::from("kind"),
            Val::from("plain"),
            Val::from("kind"),
            Val::from("plain"),
            Val::from("kind"),
            Val::from("plain"),
            Val::from("none"),
            Val::from("either"),
            Val::from("lone"),
            Val::from("sourced from s"),
            Val::from("wrapped w"),
            Val::from("a plain"),
            Val::Bool(true),
            Val::Bool(true),
        ]);
        for conf in [None, Some(val!({"jit": {"threshold": 1}}))] {
            let out = compile_and_run_project_with_std_conf(src, conf)
                .unwrap_or_else(|e| panic!("run failed: {e}"));
            assert_eq!(out, expected);
        }
    }

    /// A namespace offers what it imports under its own name: its type's
    /// constructor, a variant, a function, and a function reference, through an
    /// alias or another re-export too. Its own definition of a name still wins.
    #[test]
    fn calls_reach_types_and_functions_through_a_reexport() {
        let src = r#"::b::api ns
E1 type { from: Str }
Kind enum { Plain, Wrapped(E1) }
describe fn (e: E1): Any { `described ${e.from}` }
own fn (): Any { "api" }

::reexport ns
E1 ::b::api/E1
Kind ::b::api/Kind
describe ::b::api/describe

::again ns
::up ::reexport
E1 ::up/E1
Kind ::up/Kind
describe ::up/describe

::shadowing ns
own fn (): Any { "shadowing" }

::t ns
::alias ::again
E1 ::again/E1
take fn (x: ::reexport/E1): Any { x.from }
run fn (): Vec {
    direct ::reexport/E1({from: "direct"})
    named E1(from: "named")
    chained ::again/E1(from: "chained")
    aliased ::alias/E1({from: "aliased"})
    [
        direct.from, named.from, chained.from, aliased.from,
        is-type(direct, ::b::api/E1),
        eq(::reexport/Kind.Plain, ::b::api/Kind.Plain),
        ::alias/Kind.Wrapped({from: "wrapped"}).from,
        ::reexport/describe(direct), ::alias/describe(chained),
        first(map([{from: "mapped"}], ::reexport/E1)).from,
        first(map([direct], ::alias/describe)),
        take(chained),
        ::shadowing/own()
    ]
}
run()
run()
run()"#;
        let expected = Val::vec(vec![
            Val::from("direct"),
            Val::from("named"),
            Val::from("chained"),
            Val::from("aliased"),
            Val::Bool(true),
            Val::Bool(true),
            Val::from("wrapped"),
            Val::from("described direct"),
            Val::from("described chained"),
            Val::from("mapped"),
            Val::from("described direct"),
            Val::from("chained"),
            Val::from("shadowing"),
        ]);
        for conf in [None, Some(val!({"jit": {"threshold": 1}}))] {
            let out = compile_and_run_project_with_std_conf(src, conf)
                .unwrap_or_else(|e| panic!("run failed: {e}"));
            assert_eq!(out, expected);
        }
    }

    /// An overload set routes a tagged argument to the overload it has an arrow
    /// to, built-in parameter types included, whichever overload is declared
    /// last. Overloads that take the argument as it is still win, and an
    /// unrelated custom type doesn't get in the way. Calls and `map` callbacks
    /// dispatch alike.
    #[test]
    fn overload_dispatch_routes_through_arrows() {
        let src = r#"::a ns
Label type { text: Str }
Other type { n: Int }
Point type { x: Int }
Tag type { name: Str }
Label -> Str fn (l: Label): Str { l.text }
Point -> Vec fn (p: Point): Vec { [p.x] }
Label -> Tag fn (l: Label): Tag { Tag({name: l.text}) }
str-first fn
(s: Str): Any { `str ${s}` },
(v: Vec): Any { "vec" }
str-last fn
(v: Vec): Any { "vec" },
(s: Str): Any { `str ${s}` }
past-others fn
(i: Int): Any { "int" },
(s: Str): Any { `str ${s}` },
(v: Vec): Any { "vec" },
(b: Bool): Any { "bool" }
two-args fn
(n: Int, s: Str): Any { `${n} ${s}` },
(n: Int, v: Vec): Any { "vec" }
past-custom fn
(s: Str): Any { `str ${s}` },
(o: Other): Any { "other" }
custom-target fn
(t: Tag): Any { `tag ${t.name}` },
(o: Other): Any { "other" }
own-type fn
(s: Str): Any { `str ${s}` },
(l: Label): Any { "own" },
(v: Vec): Any { "vec" }
any-sibling fn
(s: Str): Any { `str ${s}` },
(x: Any): Any { "any" },
(v: Vec): Any { "vec" }
union-sibling fn
(u: Label | Int): Any { "union" },
(s: Str): Any { `str ${s}` }
lone fn (s: Str): Any { `str ${s}` }

::t ns
l ::a/Label({text: "l"})
hold fn (x: Any): Any { x }
run fn (): Vec {
    label hold(l)
    point hold(::a/Point({x: 1}))
    by-value ::a/str-first
    callbacks flatten([
        map([label], ::a/str-first), map([label], ::a/str-last),
        map([label], ::a/past-custom), map(["s", label], ::a/past-others),
        map([label], ::a/lone), [by-value(label)], [call(first(["::a/str-last"]), [label])]
    ])
    [
        ::a/str-first(label), ::a/str-last(label), ::a/past-others(label),
        ::a/two-args(1, label), ::a/past-custom(label), ::a/custom-target(label),
        ::a/own-type(label), ::a/any-sibling(label), ::a/union-sibling(label),
        ::a/str-first(point), ::a/str-first("s"), ::a/str-last([1]),
        ...callbacks
    ]
}
run()
run()
run()"#;
        let expected = strs(&[
            "str l", "str l", "str l", "1 l", "str l", "tag l", "own", "any", "union",
            "vec", "str s", "vec",
            "str l", "str l", "str l", "str s", "str l", "str l", "str l", "str l",
        ]);
        for conf in [None, Some(val!({"jit": {"threshold": 1}}))] {
            let out = compile_and_run_project_with_std_conf(src, conf)
                .unwrap_or_else(|e| panic!("run failed: {e}"));
            assert_eq!(out, expected);
        }
    }

    /// Arrows that reach two overloads don't choose between them: the call stays
    /// on the overload it resolved to, whose parameter check then reports the
    /// mismatch. Neither does an argument route where its arrow can't run: at a
    /// nullable type, or a built-in value to a built-in type.
    #[test]
    fn overload_dispatch_does_not_guess_between_arrows() {
        let src = r#"::a ns
Label type { text: Str }
Label -> Str fn (l: Label): Str { l.text }
Label -> Vec fn (l: Label): Vec { [l.text] }
two fn
(s: Str): Any { "str" },
(v: Vec): Any { "vec" },
(i: Int): Any { "int" }
keeps-resolved fn
(s: Str): Any { "str" },
(v: Vec): Any { "vec" }
nullable fn
(s: Str?): Any { "str" },
(i: Int): Any { "int" }
builtin-value fn
(s: Str): Any { "str" },
(v: Vec): Any { "vec" }

::t ns
l ::a/Label({text: "l"})
hold fn (x: Any): Any { x }
describe fn (r: Result): Any { if-err(r, (e) { e.message }) }
run fn (): Vec {
    label hold(l)
    [
        describe(::a/two(label)),
        ::a/keeps-resolved(label),
        describe(::a/nullable(label)),
        describe(::a/builtin-value(hold(1)))
    ]
}
run()
run()
run()"#;
        let expected = strs(&[
            "parameter `i` of `::a/two` expected Int, got Label",
            "vec",
            "parameter `i` of `::a/nullable` expected Int, got Label",
            "parameter `v` of `::a/builtin-value` expected Vec, got Int",
        ]);
        for conf in [None, Some(val!({"jit": {"threshold": 1}}))] {
            let out = compile_and_run_project_with_std_conf(src, conf)
                .unwrap_or_else(|e| panic!("run failed: {e}"));
            assert_eq!(out, expected);
        }
    }

    /// An arrow's failure halts the call to a dispatched overload, as it does
    /// for a lone function, on a call and on a self tail call.
    #[test]
    fn dispatched_overload_arrow_failure_halts() {
        let declarations = r#"::t ns
Bad type { n: Int }
E1 type { from: Str }
Bad -> E1 fn (b: Bad): E1 { err("arrow failed") }
take fn
(x: E1): Any { x.from },
(x: Str): Any { "str" }
tail fn
(x: E1): Any { x.from },
(x: Vec): Any { tail(first(x)) }
call-any fn (x: Any): Any { take(x) }
tail-any fn (x: Any): Any { tail(x) }
"#;
        for call in ["call-any(Bad({n: 1}))", "tail-any([Bad({n: 1})])"] {
            let src = format!("{declarations}{call}");
            for conf in [None, Some(val!({"jit": {"threshold": 1}}))] {
                let err = compile_and_run_project_with_std_conf(&src, conf)
                    .expect_err("the arrow's failure halts");
                assert!(err.contains("arrow failed"), "{call}: {err}");
            }
        }
    }

    /// A function's tail call to itself gets its implicit arrows as any call
    /// does, in both tiers, and goes on looping: a compiled loop that nested a
    /// call per conversion would hit the recursion limit here. The self call
    /// used to pass the value unconverted.
    #[test]
    fn self_tail_calls_get_the_implicit_arrow() {
        let src = r#"::t ns
Payload type { secret: Str }
Label type { text: Str }
Count type { n: Int }
E1 type { from: Str }
E2 type { from: Str }
Payload -> E1 fn (p: Payload): E1 { E1({from: "e1"}) }
Payload -> E2 fn (p: Payload): E2 { E2({from: "e2"}) }
Label -> Str fn (l: Label): Str { l.text }
Count -> Int fn (c: Count): Int { c.n }
walk fn (x: E1, n: Int, q: Any): Any {
    if(eq(n, 0), x.from, walk(q, sub(n, 1), q))
}
walk-cond fn cond (x: E1, n: Int, q: Any): Any {
    eq(n, 0) => { x.from }
    => { walk-cond(q, sub(n, 1), q) }
}
two fn (x: E1, y: E2, n: Int, q: Any): Any {
    if(eq(n, 0), `${x.from} ${y.from}`, two(q, q, sub(n, 1), q))
}
to-str fn (s: Str, n: Int, q: Any): Any {
    if(eq(n, 0), s, to-str(q, sub(n, 1), q))
}
to-int fn (i: Int, n: Int, q: Any): Any {
    if(eq(n, 0), i, to-int(q, sub(n, 1), q))
}
same-object fn (x: E1, n: Int): Any {
    if(eq(n, 0), x.from, same-object(x, sub(n, 1)))
}
wrapped fn (x: Any): Any { x }
through-ok fn (x: E1, n: Int, q: Any): Any {
    if(eq(n, 0), x.from, through-ok(wrapped(q), sub(n, 1), q))
}
run fn (): Vec {
    p Payload({secret: "s"})
    start E1({from: "start"})
    [
        walk(start, 10000, p), walk-cond(start, 10000, p), walk(start, 0, p),
        two(start, E2({from: "other"}), 3, p),
        to-str("start", 3, Label({text: "label"})),
        to-int(0, 3, Count({n: 7})),
        same-object(start, 1000),
        through-ok(start, 3, p)
    ]
}
run()
run()
run()"#;
        let expected = Val::vec(vec![
            Val::from("e1"),
            Val::from("e1"),
            Val::from("start"),
            Val::from("e1 e2"),
            Val::from("label"),
            Val::Int(7),
            Val::from("start"),
            Val::from("e1"),
        ]);
        for conf in [None, Some(val!({"jit": {"threshold": 1}}))] {
            let out = compile_and_run_project_with_std_conf(src, conf)
                .unwrap_or_else(|e| panic!("run failed: {e}"));
            assert_eq!(out, expected);
        }
    }

    /// A parameter's built-in type is checked after its arrow has run: a self
    /// tail call that converts the value passes the check, one with no arrow
    /// for the value fails it, in both tiers and on the first iteration or a
    /// later one.
    #[test]
    fn self_tail_call_arrows_run_before_the_parameter_check() {
        let src = r#"::t ns
Label type { text: Str }
Count type { n: Int }
Plain type { n: Int }
Label -> Str fn (l: Label): Str { l.text }
Count -> Int fn (c: Count): Int { c.n }
to-str fn (s: Str, n: Int, q: Any): Any {
    if(eq(n, 0), s, to-str(q, sub(n, 1), q))
}
to-int fn (i: Int, n: Int, q: Any): Any {
    if(eq(n, 0), i, to-int(q, sub(n, 1), q))
}
to-dec fn (d: Dec, n: Int, q: Any): Any {
    if(eq(n, 0), d, to-dec(q, sub(n, 1), q))
}
overloaded fn
(v: Vec, n: Int, q: Any): Any { "vec" },
(s: Str, n: Int, q: Any): Any { if(eq(n, 0), s, overloaded(q, sub(n, 1), q)) }
run fn (): Vec {
    plain Plain({n: 1})
    failed-str to-str("start", 3, plain)
    failed-int to-int(0, 3, plain)
    failed-overload overloaded("start", 3, plain)
    [
        to-str("start", 3, Label({text: "label"})),
        to-int(0, 3, Count({n: 7})),
        to-dec(0.5, 3, 2),
        overloaded("start", 3, Label({text: "label"})),
        is-err(failed-str), is-err(failed-int), is-err(failed-overload)
    ]
}
run()
run()
run()"#;
        let expected = Val::vec(vec![
            Val::from("label"),
            Val::Int(7),
            Val::Dec(fastnum::D256::from(2)),
            Val::from("label"),
            Val::Bool(true),
            Val::Bool(true),
            Val::Bool(true),
        ]);
        for conf in [None, Some(val!({"jit": {"threshold": 1}}))] {
            let out = compile_and_run_project_with_std_conf(src, conf)
                .unwrap_or_else(|e| panic!("run failed: {e}"));
            assert_eq!(out, expected);
        }
    }

    /// An arrow's failure on a self tail call halts the run, in both tiers:
    /// an Err once it's consumed, as on any call, and a `fail` at once, after
    /// an earlier argument's arrow has run.
    #[test]
    fn self_tail_call_arrow_failure_halts() {
        let declarations = r#"::t ns
Good type { n: Int }
Bad type { n: Int }
E1 type { from: Str }
E2 type { from: Str }
Good -> E1 fn (g: Good): E1 { E1({from: "good"}) }
Bad -> E1 fn (b: Bad): E1 { err("arrow failed") }
Bad -> E2 fn (b: Bad): E2 { fail("arrow failed") }
walk fn (x: E1, n: Int, q: Any): Any {
    if(eq(n, 0), x.from, walk(q, sub(n, 1), q))
}
two fn (x: E1, y: E2, n: Int, p: Any, q: Any): Any {
    if(eq(n, 0), x.from, two(p, q, sub(n, 1), p, q))
}
"#;
        for call in [
            r#"walk(E1({from: "start"}), 2, Bad({n: 1}))"#,
            r#"two(E1({from: "a"}), E2({from: "b"}), 2, Good({n: 1}), Bad({n: 1}))"#,
        ] {
            let src = format!("{declarations}{call}");
            for conf in [None, Some(val!({"jit": {"threshold": 1}}))] {
                let err = compile_and_run_project_with_std_conf(&src, conf)
                    .expect_err("the arrow's failure halts");
                assert!(err.contains("arrow failed"), "{call}: {err}");
            }
        }
    }

    /// An arrow's source is its qualified type too: a value doesn't run the
    /// arrow declared for a same-named type in another namespace, and a local
    /// type named like a core one has arrows of its own, wherever it's declared.
    #[test]
    fn same_named_arrow_sources_keep_to_their_namespaces() {
        let src = r#"::a ns
Secret type { value: Str }
Out type { kind: Str }
Secret -> Out fn (s: Secret): Out { Out({kind: "from a"}) }
Secret -> Str fn (s: Secret): Str { "core str" }
build fn (x: Any): Any { Out(x) }

::b ns
Secret type { kind: Str }
make fn (): Any { Secret({kind: "copied"}) }

::c ns
Reduced type { text: Str }
Holder type { n: Int }
Holder -> Reduced fn (h: Holder): Reduced { Reduced({text: "local type"}) }
local fn (h: Any): Any { Reduced(h).text }

::t ns
run fn (): Vec {
    [
        ::a/build(::a/Secret({value: "v"})).kind,
        is-err(::a/build(::b/make())),
        Str(::a/Secret({value: "v"})),
        ::c/local(::c/Holder({n: 1}))
    ]
}
run()
run()
run()"#;
        let expected = Val::vec(vec![
            Val::from("from a"),
            // `::a`'s arrow isn't `::b/Secret`'s, and no record is copied
            // into another type.
            Val::Bool(true),
            Val::from("core str"),
            Val::from("local type"),
        ]);
        for conf in [None, Some(val!({"jit": {"threshold": 1}}))] {
            let out = compile_and_run_project_with_std_conf(src, conf)
                .unwrap_or_else(|e| panic!("run failed: {e}"));
            assert_eq!(out, expected);
        }
    }

    /// A type from another namespace takes named arguments when it is
    /// imported in a body, as `Sh ::geo/Shape`, as well as at the top of the
    /// namespace. The local import names the type it is bound to, even over
    /// a type of the same name, rather than shadowing types as a local value.
    #[test]
    fn named_arguments_build_variants_of_imported_enums() {
        let src = r#"::geo ns
Circle type { radius: Dec }
Shape enum { Circle(Circle), Dot }
Bird type { species: Str }
Animal enum open { Dog }
Bird -> Animal.Bird
Label type { text: Str }

::t ns
Shape ::geo/Shape
::g ::geo
Label type { name: Str }

probe fn (): Vec {
    imported Shape.Circle(radius: 1.0)
    Sh ::geo/Shape
    local Sh.Circle(radius: 2.0)
    mapped Sh.Circle({radius: 3.0})
    Fauna ::g/Animal
    enrolled Fauna.Bird(species: "Eagle")
    outer Label(name: "outer")
    Label ::geo/Label
    inner Label(text: "inner")
    [imported.radius, local.radius, mapped.radius, is-type(local, ::geo/Shape),
     enrolled.species, outer.name, inner.text]
}
probe()
probe()"#;
        assert_same_with_and_without_jit(
            src,
            &val!([1.0, 2.0, 3.0, true, "Eagle", "outer", "inner"]),
        );
    }

    /// At the top of a namespace, the project pipeline points a reference to
    /// an import at what it imports. A reference with a path keeps it, so
    /// `Shape.Circle(...)` on an imported enum builds the variant, by name or
    /// from a Map, and `config.port` on an imported value reads the field.
    /// The rewrite used to drop the path, leaving `::geo/Shape(...)`.
    #[test]
    fn imported_enum_variants_at_namespace_scope() {
        let src = r#"::geo ns
Circle type { radius: Dec }
Shape enum { Circle(Circle), Dot }
config {port: 8080}

::t ns
Shape ::geo/Shape
config ::geo/config
named Shape.Circle(radius: 1.0)
mapped Shape.Circle({radius: 2.0})
dot Shape.Dot
port config.port
[named.radius, mapped.radius, is-type(named, ::geo/Shape), is-type(dot, ::geo/Shape), port]"#;
        let expected = val!([1.0, 2.0, true, true, 8080]);
        for conf in [None, Some(val!({"jit": {"threshold": 1}}))] {
            let out = compile_and_run_project_with_std_conf(src, conf)
                .unwrap_or_else(|e| panic!("run failed: {e}"));
            assert_eq!(out, expected);
        }
    }

    /// Variants that arrows add to a core open enum construct and match from
    /// any namespace, whether the arrow is in the enum's namespace or in one
    /// before or after it. Another namespace builds the core enum from its
    /// declaration, which used to leave the arrow variants out, so
    /// `Heard.PeriodEnded(...)` failed there with "does not have variant".
    #[test]
    fn arrow_variants_of_core_enums_construct_in_other_namespaces() {
        let src = r#"::rl::a-ext ns
Missed type { by: Str }
Missed -> Heard.Missed

::rl::core ns
Heard meta {core: true} enum open { Changed, Deadline }
PeriodEnded type { period: Str }
PeriodEnded -> Heard.PeriodEnded
q3 Heard.PeriodEnded(period: "Q3")

::rl::z-ext ns
Lapsed type { days: Int }
Lapsed -> Heard.Lapsed

::rl::p ns
why fn match (h: Heard): Str {
    Heard.Changed => { "changed" }
    Heard.PeriodEnded => { h.period }
    Heard.Missed => { h.by }
    Heard.Lapsed => { Str(h.days) }
    _ => { "other" }
}

::rl::t ns
top Heard.PeriodEnded({period: "Q4"})
in-body fn (): Vec {
    [
        ::rl::p/why(Heard.PeriodEnded(period: "Q1")),
        ::rl::p/why(Heard.Missed({by: "ops"})),
        ::rl::p/why(Heard.Lapsed(days: 3)),
    ]
}
concat([::rl::p/why(::rl::core/q3), ::rl::p/why(top)], in-body(), [::rl::p/why(Heard.Changed)])"#;
        let expected = strs(&["Q3", "Q4", "Q1", "ops", "3", "changed"]);
        for conf in [None, Some(val!({"jit": {"threshold": 1}}))] {
            let out = compile_and_run_project_with_std_conf(src, conf)
                .unwrap_or_else(|e| panic!("run failed: {e}"));
            assert_eq!(out, expected);
        }
    }

    /// In a match whose arms name `Result`, the other arms test the value an
    /// `Ok` holds and never match an `Err`; `Any` and `_` see the Result.
    /// Those arms used to test the Result itself, so `"a" =>` never matched
    /// `Ok("a")`.
    #[test]
    fn match_arms_beside_result_arms_test_the_ok_value() {
        let src = r#"::t ns
S type "a" | "b" | "c"
get-s fn (x: Str): S { if(eq(x, "bad"), err("a"), x) }
pick fn (x: Str): Str {
    match get-s(x) {
        Result.Err => { "err" }
        "a" => { "A" }
        S (s) => { `S ${s}` }
        _ => { "default" }
    }
}
held fn (): Str {
    match get-s("bad") {
        "a" => { "held a" }
        Result.Ok => { "ok" }
        Any => { "any" }
    }
}
[pick("a"), pick("b"), pick("bad"), held()]"#;
        assert_same_with_and_without_jit(src, &strs(&["A", "S b", "err", "any"]));
    }

    /// A runtime error that a native meets while running Hot code reaches a
    /// containing boundary with its message. The halt used to carry `null`,
    /// so `hot test` printed "Test execution error: " and nothing more.
    #[test]
    fn contained_runtime_error_keeps_its_message() {
        let src = r#"::t ns
Color enum { Red, Green }
bogus fn (): Vec {
    c Color
    map([1], (x) { c.Blue })
}
attempt ::hot::internal::exec/contain(bogus, [])
[
    is-err(attempt),
    is-type(err-value(attempt), ::hot::run/Failure),
    contains(err-message(attempt), "Type '::t/Color' does not have variant 'Blue'"),
]"#;
        assert_same_with_and_without_jit(src, &val!([true, true, true]));
    }

    /// Like the Map form, a named call on a type with custom constructors goes
    /// to the default constructor, which still checks `where` constraints.
    /// A type declared twice takes names in either order, and a one-parameter
    /// constructor taking `Any` leaves the Map to the default constructor.
    #[test]
    fn named_arguments_build_types_with_custom_constructors() {
        let src = r#"::t ns
Tag type { name: Str }
fn (name: Str): Tag { Tag({name: `ctor:${name}`}) }
Spot type { x: Int, y: Int }
Spot type fn (x: Int, y: Int): Spot { Spot({x: mul(x, 10), y}) }
Pair type fn (a: Int, b: Int): Pair { Pair({a: mul(a, 10), b}) }
Pair type { a: Int, b: Int }
Box type { value: Any }
fn (v: Any): Box { Box({value: [v]}) }
Age type { years: Int where gte(%, 0) }
fn (years: Int): Age { Age({years: add(years, 1)}) }

probe fn (): Vec {
    tag Tag(name: "a")
    spot Spot(x: 1, y: 2)
    pair Pair(a: 1, b: 2)
    box Box(value: 3)
    [tag.name, Tag("b").name, is-type(tag, Tag), spot.x, Spot(1, 2).x, pair.a,
     Pair(1, 2).a, box.value, Box(3).value, is-err(Age(years: -1))]
}
probe()
probe()"#;
        assert_same_with_and_without_jit(
            src,
            &val!(["a", "ctor:b", true, 1, 10, 1, 10, 3, [3], true]),
        );
    }

    #[test]
    fn named_arguments_must_fit_the_callee() {
        let types = r#"::t ns
User type { name: Str, email: Str, age: Int? }
Shape enum { Circle(Circle), Dot }
Circle type { radius: Dec }
Point type fn (x: Int, y: Int): Point { Point({x, y}) }
Temp type { celsius: Dec }
fn (m: Map): Temp { Temp({celsius: m.c}) }
Box type { value: Any }
fn (v: Str | Map): Box { Box({value: [v]}) }
greet fn (name: Str): Str { name }
"#;
        for (call, message) in [
            (
                r#"User(nme: "Ada", email: "a@b.c")"#,
                "`User` has no field `nme`. Did you mean `name`?",
            ),
            (r#"User(name: "Ada")"#, "Missing required field `email`."),
            (r#"User(age: 3)"#, "Missing required fields `name`, `email`."),
            (r#"User("Ada", email: "a@b.c")"#, "Pass every field by name"),
            (r#"greet(name: "Ada")"#, "`greet` isn't a record type."),
            (r#"Point(x: 1, y: 2)"#, "`Point` has no fields to name."),
            (
                r#"Temp(celsius: 1.0)"#,
                "`Temp` has a constructor that takes one Map, `(m: Map)`",
            ),
            (r#"Box(value: 1)"#, "takes one Map, `(v: Str | Map)`"),
            (r#"Shape(radius: 1.0)"#, "`Shape` is an enum."),
            (r#"Shape.Dot(radius: 1.0)"#, "`Shape.Dot` carries no data."),
            (r#"Shape.Square(side: 1.0)"#, "`Shape` has no variant `Square`."),
            (
                r#"::t/Shape.Square(side: 1.0)"#,
                "`::t/Shape` has no variant `Square`.",
            ),
            (r#"::t/Shape.Dot(radius: 1.0)"#, "`::t/Shape.Dot` carries no data."),
            (
                r#""Ada" |> User(email: "a@b.c")"#,
                "A piped value can't fill a named field.",
            ),
        ] {
            let src = format!("{types}probe fn () {{ {call} }}\nprobe()");
            let err = compile_and_run_with_std(&src).expect_err(call);
            assert!(err.contains(message), "{call}: {err}");
            assert!(err.contains("NamedArgument"), "{call}: {err}");
        }
    }

    /// A parameter or local named like a type shadows it, so a call by that
    /// name goes to the local value and takes no named arguments. A
    /// qualified call, a lazy parameter, and a call before the local is bound
    /// still build the type.
    #[test]
    fn named_arguments_respect_locals_that_shadow_a_type() {
        let types = "::t ns\nShape type { radius: Dec }\n";
        for body in [
            "draw fn (Shape: Fn) { Shape(radius: 1.0) }\ndraw((m) { m })",
            "probe fn () {\n    Shape (m) { m }\n    Shape(radius: 1.0)\n}\nprobe()",
            "map([1], (Shape) { Shape(radius: 1.0) })",
        ] {
            let err = compile_and_run_with_std(&format!("{types}{body}")).expect_err(body);
            assert!(err.contains("`Shape` is a local value here"), "{body}: {err}");
            assert!(err.contains("NamedArgument"), "{body}: {err}");
        }
        let src = [
            types,
            r#"draw fn (Shape: Fn) { ::t/Shape(radius: 1.0) }
late fn (lazy Shape: Any) { Shape(radius: 2.0) }
probe fn () {
    before Shape(radius: 3.0)
    Shape (m) { m }
    before
}
check fn (s: Any, radius: Dec): Vec { [is-type(s, ::t/Shape), eq(s.radius, radius)] }
[check(draw((m) { m }), 1.0), check(late(1), 2.0), check(probe(), 3.0)]"#,
        ]
        .concat();
        assert_same_with_and_without_jit(
            &src,
            &val!([[true, true], [true, true], [true, true]]),
        );
    }

    /// The text a run ends with: its value, or its failure.
    fn run_text(src: &str, conf: Option<Val>) -> String {
        match compile_and_run_with_std_conf(src, conf) {
            Ok(value) => format!("OK:{value:?}"),
            Err(error) => error,
        }
    }

    #[test]
    fn a_failed_str_conversion_halts_a_template() {
        // The conversion's Err, or its halt, was rendered into the text and
        // the run went on with a successful string.
        for body in [r#"err("cannot render")"#, r#"fail("render halts")"#] {
            let src = format!(
                r#"::t ns
Tag type {{ name: Str }}
Tag -> Str fn (t: Tag): Str {{ {body} }}
show fn (t: Tag): Str {{
    text `rendered: ${{t}}`
    concat(text, " then-continued")
}}
show(Tag({{name: "a"}}))"#
            );
            for conf in [None, Some(crate::val!({"jit": {"threshold": 1}}))] {
                let text = run_text(&src, conf);
                assert!(
                    !text.contains("then-continued"),
                    "the run went on past a failed conversion ({body}): {text}"
                );
                assert!(
                    text.contains("cannot render") || text.contains("render halts"),
                    "{body}: {text}"
                );
            }
        }
    }

    #[test]
    fn a_template_nested_too_deeply_is_an_error() {
        // It rendered `<template-recursion>` in place of the rest.
        let src = r#"::t ns
Node type { value: Int, next: Any }
Node -> Str fn (n: Node): Str { if(is-null(n.next), `${n.value}`, `${n.value},${n.next}`) }
chain fn (n: Int, tail: Any): Any { if(lte(n, 0), tail, chain(sub(n, 1), Node({value: n, next: tail}))) }
`${chain(40, null)}`"#;
        let text = run_text(src, None);
        assert!(text.contains("nested too deeply"), "{text}");
        assert!(!text.contains("template-recursion"), "{text}");
    }

    #[test]
    fn recursion_through_a_parallel_flow_meets_a_limit() {
        // Each branch's VM counted calls from zero, so this ran until the
        // system refused another thread.
        let src = r#"::t ns
f fn (n: Int): Int {
    p parallel {
        a f(add(n, 1))
        b 1
    }
    add(p.a, p.b)
}
f(0)"#;
        let text = run_text(src, None);
        assert!(text.contains("nested too deeply"), "{text}");
    }

    #[test]
    fn recursion_through_pmap_meets_a_limit() {
        // Each worker's VM counted calls from zero, as a parallel branch's did.
        let src = r#"::t ns
f fn (n: Int): Int {
    first(pmap(range(4), (x) { if(eq(x, 0), f(add(n, 1)), x) }))
}
f(0)"#;
        // A limit either way: the depth of parallel work, or the native
        // stack where a build's frames are large. Four items are two chunks'
        // worth on two threads, so every level gets workers (a smaller
        // collection gets them only from the run's own VM).
        let text = run_text(src, Some(crate::val!({"engine": {"threads": 2i64}})));
        assert!(
            text.contains("nested too deeply") || text.contains("stack budget exhausted"),
            "{text}"
        );
    }

    /// Runs `src`, and counts the worker threads `pmap` started from this
    /// thread: none when it ran as `map` does.
    fn run_counting_pmap_workers(src: &str, conf: Val) -> (String, usize) {
        use crate::lang::hot::coll::PMAP_WORKERS_STARTED;
        let before = PMAP_WORKERS_STARTED.with(|started| started.get());
        let text = run_text(src, Some(conf));
        (text, PMAP_WORKERS_STARTED.with(|started| started.get()) - before)
    }

    #[test]
    fn pmap_runs_small_collections_in_parallel() {
        // Three items with engine.threads=4 get a worker VM each. Fewer than
        // two chunks' worth (8) used to run as sequential `map`.
        let src = "::t ns\npmap([1, 2, 3], (x: Int): Int { mul(x, 2) })";
        let (text, workers) =
            run_counting_pmap_workers(src, crate::val!({"engine": {"threads": 4i64}}));
        assert_eq!(text, "OK:Vec([Int(2), Int(4), Int(6)])");
        assert_eq!(workers, 3);

        // One thread, or one item, has nothing to run beside it.
        let (text, workers) =
            run_counting_pmap_workers(src, crate::val!({"engine": {"threads": 1i64}}));
        assert_eq!(text, "OK:Vec([Int(2), Int(4), Int(6)])");
        assert_eq!(workers, 0);
        let (text, workers) = run_counting_pmap_workers(
            "::t ns\npmap([1], (x: Int): Int { mul(x, 2) })",
            crate::val!({"engine": {"threads": 4i64}}),
        );
        assert_eq!(text, "OK:Vec([Int(2)])");
        assert_eq!(workers, 0);
    }

    #[test]
    fn nothing_a_branch_sets_outlives_it_on_its_thread() {
        // Branch threads run branches of one run after another's. Each run
        // here takes the threads the one before it left waiting.
        let conf = || Some(crate::val!({"engine": {"threads": 4i64}}));
        let sets = r#"::t ns
::ctx ::hot::ctx
r parallel {
    a do { ::ctx/set("left", "behind") ::ctx/set-secret("left-secret", "behind") 1 }
    b do { ::ctx/set("left", "behind") 2 }
}
r"#;
        let reads = r#"::t ns
::ctx ::hot::ctx
r parallel {
    a ::ctx/get("left", "none")
    b ::ctx/get("left-secret", "none")
}
[r.a, r.b, pmap([1, 2, 3], (i) { ::ctx/get("left", "none") })]"#;
        let fails = r#"::t ns
r parallel {
    a fail("a branch halts")
    b 2
}
r"#;
        let clean = run_text(reads, conf());
        assert!(clean.starts_with("OK:"), "{clean}");
        assert!(clean.contains("none") && !clean.contains("behind"), "{clean}");
        for _ in 0..10 {
            let set = run_text(sets, conf());
            assert!(set.starts_with("OK:"), "{set}");
            let failed = run_text(fails, conf());
            assert!(failed.contains("a branch halts"), "{failed}");
            assert_eq!(run_text(reads, conf()), clean);
        }
    }

    #[test]
    fn what_a_branch_contains_its_siblings_never_see() {
        // The branches shared one failure state: a sibling took a halt that
        // was contained for its own, or for the flow's.
        let src = r#"::t ns
ctn ::hot::internal::exec/contain
count fn (n: Int): Int { reduce(range(n), (acc, i) { if(is-err(ctn(() { fail("contained") })), add(acc, 1), acc) }, 0) }
step fn (x: Int): Int { mod(add(mul(x, 7), 3), 1009) }
walk fn (n: Int): Int { reduce(range(n), (acc, i) { step(add(acc, i)) }, 0) }
flow fn (n: Int): Vec {
    r parallel {
        a count(n)
        b walk(mul(n, 40))
        c parallel { d count(n) e walk(mul(n, 40)) }
    }
    [r.a, r.b, r.c.d, r.c.e]
}
[flow(100), pmap([50, 50], flow)]"#;
        let conf = |threads: i64, threshold: i64| {
            Some(val!({"engine": {"threads": threads}, "jit": {"threshold": threshold}}))
        };
        let alone = run_text(src, conf(1, 1));
        assert!(alone.starts_with("OK:"), "{alone}");
        for threshold in [1, 100] {
            for _ in 0..3 {
                assert_eq!(run_text(src, conf(4, threshold)), alone);
            }
        }
    }

    #[test]
    fn branches_that_halt_together_fail_with_what_halted_one() {
        let deep = "down fn (n: Int): Int { if(lte(n, 0), 0, add(1, down(sub(n, 1)))) }";
        for (branch, says) in [
            ("down(100000000)", "recursion"),
            (r#"fail("a branch fails")"#, "a branch fails"),
            (r#"parallel { c down(100000000) d down(100000000) }"#, "recursion"),
            (r#"add(1, err("a branch errs"))"#, "a branch errs"),
        ] {
            let flow = format!("::t ns\n{deep}\nr parallel {{ a {branch} b {branch} }}\n[r.a, r.b]");
            for threshold in [1i64, 100] {
                let conf = val!({"engine": {"threads": 4i64}, "jit": {"threshold": threshold}});
                for _ in 0..3 {
                    let text = run_text(&flow, Some(conf.clone()));
                    assert!(!text.starts_with("OK:"), "{branch}: {text}");
                    assert!(text.contains(says), "{branch}: {text}");
                }
            }
        }
    }

    #[test]
    fn branches_read_what_earlier_levels_computed() {
        // `c` and `d` wait for `a` and `b`, and `e` and `f` for those: each
        // level's branches start with all the values before it.
        let src = r#"::t ns
twice fn (n: Int): Int { mul(n, 2) }
offset 100
run fn (n: Int): Vec {
    r parallel {
        a add(n, 1)
        b add(n, 2)
        c add(a, b)
        d mul(a, b)
        e add(add(twice(c), a), offset)
        f [a, b, c, d]
    }
    [r.a, r.b, r.c, r.d, r.e, r.f]
}
[run(1), run(5)]"#;
        for conf in [
            crate::val!({"engine": {"threads": 4i64}}),
            crate::val!({"engine": {"threads": 1i64}}),
            crate::val!({"engine": {"threads": 4i64}, "jit": {"threshold": 1}}),
        ] {
            let text = run_text(src, Some(conf));
            assert_eq!(
                text.replace("Int", "").replace("Vec", "").replace(['(', ')'], ""),
                "OK:[[2, 3, 5, 6, 112, [2, 3, 5, 6]], [6, 7, 13, 42, 132, [6, 7, 13, 42]]]"
            );
        }
    }

    #[test]
    fn a_small_pmap_inside_parallel_work_stays_sequential() {
        // Workers for every small `pmap` would multiply threads, and their
        // VMs, at each level of a function that reaches itself through one.
        // Inside a worker a small collection runs as `map` does, so this
        // recursion uses one parallel level however deep it goes. With a
        // level each it ended at the limit of 64.
        let src = r#"::t ns
f fn (n: Int): Int {
    if(gte(n, 70), n, first(pmap([add(n, 1), 0], (x) { if(eq(x, 0), 0, f(x)) })))
}
f(0)"#;
        let (text, workers) =
            run_counting_pmap_workers(src, crate::val!({"engine": {"threads": 4i64}}));
        assert_eq!(text, "OK:Int(70)");
        // The run's own VM started its two; the count is this thread's.
        assert_eq!(workers, 2);
    }

    #[test]
    fn pmap_callbacks_set_context_for_the_caller() {
        // A worker VM holds a copy of the run's context, so what a callback
        // set, or marked secret, stayed in the worker. `map` runs callbacks
        // on the caller's VM, and a small `pmap` did until it got workers.
        let conf = crate::val!({"engine": {"threads": 4i64}});
        let src = r#"::t ns
::ctx ::hot::ctx
::ctx/set("shared", "before")
pmap([1, 2, 3], (i) {
    ::ctx/set(`item-${i}`, mul(i, 10))
    ::ctx/set("shared", i)
    ::ctx/set-secret(`secret-${i}`, `value-${i}`)
})
[::ctx/get("item-1"), ::ctx/get("item-2"), ::ctx/get("item-3"), ::ctx/get("shared"), ::ctx/get("secret-2")]"#;
        let text = run_text(src, Some(conf.clone()));
        // Input order decides between workers, as it does in `map`.
        assert!(text.starts_with("OK:"), "{text}");
        assert!(text.contains("10") && text.contains("20") && text.contains("30"), "{text}");
        let by_map = run_text(&src.replace("pmap(", "map("), Some(conf));
        assert_eq!(text, by_map);
    }

    #[test]
    fn a_piped_call_resolves_as_a_direct_call_does() {
        // A pipe looked the function up its own way: it missed a namespace
        // function that shares a core name, and a local that shadows one.
        let src = r#"::t ns
length fn (x) { 42 }
g fn () {
    first (x) { "local" }
    [first([1, 2]), [1, 2] |> first(), length([1, 2, 3]), [1, 2, 3] |> length(), [1, 2, 3] |> length]
}
g()"#;
        for conf in [None, Some(crate::val!({"jit": {"threshold": 1}}))] {
            let text = run_text(src, conf);
            assert_eq!(
                text,
                r#"OK:Vec([Str("local"), Str("local"), Int(42), Int(42), Int(42)])"#
            );
        }
    }

    #[test]
    fn a_where_type_declared_in_a_function_is_checked() {
        // Its constraint was never checked: 80 passed for a type that
        // wants more than 100000. It is a type of its own now, checked as
        // one declared at the top of the namespace is.
        let src = r#"::t ns
fd fn (p: Int): Any {
    Big type Int where gt(%, 100000)
    q: Big p
    q
}
[fd(200000), is-err(fd(80)), err-message(fd(80))]"#;
        for conf in [
            None,
            Some(crate::val!({"jit": {"threshold": 1}})),
            Some(crate::val!({"jit": {"mode": "disabled"}})),
        ] {
            assert_eq!(
                run_text(src, conf),
                r#"OK:Vec([Int(200000), Bool(true), Str("`q` failed `Big` (gt(%, 100000))")])"#
            );
        }
    }

    #[test]
    fn types_declared_in_a_function_are_checked_as_types_of_the_namespace_are() {
        // Fields, payloads, literal unions and nested records of types
        // declared in a body went unchecked or were refused.
        let src = r#"::t ns
f fn (n: Int, bad: Any): Any {
    Pt type { n: Int }
    Row type { qty: Int where gt(%, 0), pt: Pt }
    Kind enum { Small(Int where lt(%, 10)), Many(Vec<Pt>), Maybe(Pt?), None }
    Sev type "low" | "high"
    pick fn (k: Kind): Any {
        match k {
            Kind.Small(v) => { add(v, 1) }
            Kind.Many(pts) => { length(pts) }
            Kind.Maybe(p) => { is-null(p) }
            Kind.None => { "none" }
        }
    }
    [
        is-err(Row({qty: n, pt: {n: 1}})),
        is-err(Row({qty: 1, pt: bad})),
        is-err(Kind.Small(add(n, 50))),
        is-err(Kind.Many([bad])),
        pick(Kind.Small(3)),
        pick(Kind.Many([{n: 1}, {n: 2}])),
        pick(Kind.Maybe(null)),
        pick(Kind.None),
        is-type("high", Sev),
        is-type("mid", Sev),
    ]
}
[f(0, "bad"), f(2, "bad")]"#;
        for conf in [
            None,
            Some(crate::val!({"jit": {"threshold": 1}})),
            Some(crate::val!({"jit": {"mode": "disabled"}})),
        ] {
            assert_eq!(
                run_text(src, conf),
                concat!(
                    "OK:Vec([",
                    r#"Vec([Bool(true), Bool(true), Bool(true), Bool(true), Int(4), Int(2), Bool(true), Str("none"), Bool(true), Bool(false)]), "#,
                    r#"Vec([Bool(false), Bool(true), Bool(true), Bool(true), Int(4), Int(2), Bool(true), Str("none"), Bool(true), Bool(false)])"#,
                    "])"
                )
            );
        }
    }

    #[test]
    fn a_function_declared_in_a_body_reads_that_body_wherever_it_is_called() {
        // Each of these read the wrong frame or none: a null captured by a
        // function with several signatures, a parameter of a sibling
        // signature or a rebinding in the function's own body standing in
        // for the body's variable, a function declared further down read
        // after the body returned, and a lambda made by such a function
        // once it has left the body. A parameter with an arrow was not
        // coerced, a lazy parameter of a function declared further down
        // was evaluated, and a call in a `match` pattern or in a `where`
        // predicate did not find the function.
        let src = r#"::t ns
Temp type { deg: Int }
Int -> Temp fn (n: Int): Temp { Temp({deg: n}) }
over fn (x: Any): Fn {
    f fn (a: Int): Any { [a, x] }, (a: Str): Any { [a, x] }
    f
}
coerce fn (k: Int): Any {
    read-temp fn (t: Temp): Int { add(t.deg, k) }
    read-temp(3)
}
sibling fn (y: Int): Any {
    f fn (a: Int): Any { [a, y] }, (y: Str, b: Int): Any { f(b) }
    f("s", 2)
}
rebind fn (y: Int): Any {
    walk fn (n: Int): Int {
        if(lte(n, 0), y, { y 999, add(walk(sub(n, 1)), 0) })
    }
    walk(2)
}
forward fn (x: Int): Any {
    l () { b() }
    b fn (): Int { x }
    l
}
made-inside fn (x: Int): Any {
    g fn (go: Bool): Any {
        cond {
            go => { () { g(false) } }
            => { x }
        }
    }
    g
}
handed-out fn (x: Int): Any {
    get-b fn () { b }
    b fn (): Int { x }
    get-b
}
lazy-forward fn (): Any {
    a fn (n: Int) { pick(false, boom(n), 7) }
    pick fn (c: Bool, lazy x: Any, y: Any) { if(c, x, y) }
    boom fn (n: Int) { fail("evaluated") }
    a(1)
}
pattern fn (v: Vec): Any {
    sq fn (x: Int): Int { mul(x, x) }
    match v {
        [sq(1)] => { "one" }
        _ => { "other" }
    }
}
predicate fn (n: Int): Any {
    small fn (x: Int): Bool { lt(x, 10) }
    S type Int where small(%)
    [S(3), is-err(S(n))]
}
g1 over(null)
g2 forward(5)
g3 made-inside(5)
l3 g3(true)
g4 handed-out(5)
b4 g4()
[g1(1), coerce(1), sibling(7), rebind(7), g2(), l3(), b4(), lazy-forward(), pattern([1]), pattern([2]), predicate(30)]"#;
        for conf in [
            None,
            Some(crate::val!({"jit": {"threshold": 1}})),
            Some(crate::val!({"jit": {"mode": "disabled"}})),
        ] {
            assert_eq!(
                run_text(src, conf),
                concat!(
                    "OK:Vec([Vec([Int(1), Null]), Int(4), Vec([Int(2), Int(7)]), Int(7), ",
                    r#"Int(5), Int(5), Int(5), Int(7), Str("one"), Str("other"), "#,
                    "Vec([Int(3), Bool(true)])])"
                )
            );
        }
    }

    #[test]
    fn a_function_declared_in_a_body_takes_only_its_own_arguments() {
        // One that reads the body's variables took any number of
        // arguments. A spread into a lambda was checked by the
        // interpreter and not by compiled code.
        let arity = r#"::t ns
outer fn (k: Int): Any {
    one fn (a: Any): Any { [a, k] }
    one("a", "b", "c")
}
outer(1)"#;
        let spread = r#"::t ns
f fn (): Any {
    k (a) { a }
    [k(...[ok(3)]), is-err(k(...[err("boom")]))]
}
f()"#;
        let modes = || {
            [
                None,
                Some(crate::val!({"jit": {"threshold": 1}})),
                Some(crate::val!({"jit": {"mode": "disabled"}})),
            ]
        };
        for conf in modes() {
            let out = run_text(arity, conf);
            assert!(
                out.contains("Function 'one' expects 1 arguments, but 3 were provided")
                    && !out.contains('@'),
                "{out}"
            );
        }
        for conf in modes() {
            let out = run_text(spread, conf);
            assert!(
                out.contains("boom (an Err passed to parameter `a` of a lambda"),
                "{out}"
            );
        }
    }

    #[test]
    fn a_dec_result_that_is_not_finite_is_an_err() {
        // `Inf` and `NaN` were Dec values that went on through arithmetic,
        // where `div(1, 0)` and an Int overflow are Errs.
        let src = r#"::t ns
tell fn (r: Result): Str { if(is-err(r), "err", "ok") }
big fn () { pow(10.0, 20000) }
many fn (a, b) { mul(a, b) }
power fn (a, b) { pow(a, b) }
parse fn (s) { Dec(s) }
[
    tell(many(big(), big())),
    tell(power(0, -1)),
    tell(power(0.0, 0.0)),
    tell(parse("NaN")),
    tell(parse("Infinity")),
    tell(parse("-inf")),
    tell(many(2.5, 2.0)),
    tell(add(big(), big())),
    tell(parse("1.5")),
]"#;
        for conf in [None, Some(crate::val!({"jit": {"threshold": 1}}))] {
            let text = run_text(src, conf);
            assert_eq!(
                text,
                r#"OK:Vec([Str("err"), Str("err"), Str("err"), Str("err"), Str("err"), Str("err"), Str("ok"), Str("ok"), Str("ok")])"#
            );
        }
    }

    #[test]
    fn a_core_function_reports_a_wrong_argument_the_same_in_both_tiers() {
        // The interpreter called the native, which answered in its own
        // words (or accepted the value); compiled code ran hot-std's
        // parameter check for some functions and the native for others.
        for (call, parameter) in [
            ("length(x)", "parameter `coll` of `::hot::coll/length`"),
            ("rest(x)", "parameter `coll` of `::hot::coll/rest`"),
            ("add(x, 1)", "parameter `x` of `::hot::math/add`"),
            ("sub(1, x)", "parameter `y` of `::hot::math/sub`"),
            ("lt(x, 1)", "parameter `a` of `::hot::cmp/lt`"),
            ("mod(x, 2)", "parameter `x` of `::hot::math/mod`"),
        ] {
            let src = format!(
                r#"::t ns
f fn (x) {{ {call} }}
tell fn (r: Result): Any {{ if(is-err(r), Str(r), "ok") }}
[tell(f(null)), tell(f(null))]"#
            );
            let mut answers = Vec::new();
            for conf in [
                Some(crate::val!({"jit": {"mode": "disabled"}})),
                Some(crate::val!({"jit": {"threshold": 1}})),
            ] {
                let text = run_text(&src, conf);
                assert!(
                    text.contains("ConstraintError.Violation") && text.contains(parameter),
                    "{call}: {text}"
                );
                answers.push(text);
            }
            // The same Err, to where each tier says how far the run got.
            let told = |text: &str| text.split(", location:").next().map(str::to_owned);
            assert_eq!(told(&answers[0]), told(&answers[1]), "{call}");
        }
    }

    #[test]
    fn counts_too_large_for_an_instruction_are_compile_errors() {
        // Each count was truncated, silently dropping arguments or elements.
        let args = (0..300).map(|i| i.to_string()).collect::<Vec<_>>().join(", ");
        let src = format!("::t ns\nbig fn (...r) {{ length(r) }}\nbig({args})");
        let text = run_text(&src, None);
        assert!(text.contains("at most 255 arguments"), "{text}");

        let elements = (0..64).map(|i| i.to_string()).collect::<Vec<_>>().join(", ");
        let src = format!("::t ns\nxs [100, 200]\nall [{elements}, ...xs]\nlength(all)");
        let text = run_text(&src, None);
        assert!(text.contains("can have at most 64 elements"), "{text}");

        // 63 elements and a spread still fit.
        let elements = (0..63).map(|i| i.to_string()).collect::<Vec<_>>().join(", ");
        let src = format!("::t ns\nxs [100, 200]\nall [{elements}, ...xs]\nlength(all)");
        assert_same_with_and_without_jit(&src, &Val::Int(65));

        let src = "::t ns\nxs [1, 2]\n1 |> add(...xs)";
        let text = run_text(src, None);
        assert!(text.contains("can't spread"), "{text}");
    }

    #[test]
    fn a_lambda_gives_the_same_results_across_its_tier_up() {
        // A lambda's calls are counted before it has a profile of its own,
        // and the call that reaches the threshold compiles it: results on
        // either side of that call match the interpreter's.
        let src = r#"::t ns
scale fn (xs: Vec, by: Int): Vec { map(xs, (x) { mul(x, by) }) }
few scale([1, 2, 3], 2)
many scale(range(60), 3)
mixed map(["a", 1, 2.5, null, [1]], (x) { [x, x] })
[few, length(many), last(many), length(mixed)]"#;
        let expected = crate::val!([[2, 4, 6], 60, 177, 5]);
        for threshold in [1, 2, 20, 100] {
            let out = compile_and_run_with_std_conf(
                src,
                Some(crate::val!({"jit": {"threshold": threshold}})),
            );
            assert_eq!(out, Ok(expected.clone()), "threshold {threshold}");
        }
        let out = compile_and_run_with_std_conf(src, Some(crate::val!({"jit": {"mode": "off"}})));
        assert_eq!(out, Ok(expected), "interpreter");
    }

    #[test]
    fn jit_user_call_halts_on_strict_err_argument() {
        // The halt now propagates out of the JIT frame as a run failure
        // (matching the interpreter), rather than surfacing as an Err value
        // with the failure state set — this test used to assert the latter.
        let src = r#"::t ns
ignore fn (_value: Any): Str { "callee-ran" }
through-strict-call fn (bad: Bool): Str {
    value if(bad, err("jit-strict-argument"), 1)
    ignore(value)
}
through-strict-call(false)
through-strict-call(false)
through-strict-call(true)"#;
        let out = compile_and_run_with_std_conf(src, Some(crate::val!({"jit": {"threshold": 1}})));
        let text = match &out {
            Ok(v) => format!("OK:{v:?}"),
            Err(e) => e.clone(),
        };
        assert!(
            text.contains("jit-strict-argument"),
            "halt must carry the Err payload, got {text}"
        );
        assert!(
            !text.contains("callee-ran"),
            "the callee ran despite the strict-argument halt: {text}"
        );
    }

    #[test]
    fn result_property_access_halts_on_err() {
        let programs = [
            (
                "dot",
                r#"::t ns
probe fn (bad: Bool): Str {
    result if(bad, err({message: "dot-access-strict"}), ok({message: "ok"}))
    value result.message
    `completed:${value}`
}
probe(false)
probe(false)
probe(true)"#,
            ),
            (
                "dynamic",
                r#"::t ns
probe fn (bad: Bool): Str {
    result if(bad, err({message: "dot-access-strict"}), ok({message: "ok"}))
    key "message"
    value result[key]
    `completed:${value}`
}
probe(false)
probe(false)
probe(true)"#,
            ),
            (
                "deep-path",
                r#"::t ns
probe fn (bad: Bool): Str {
    result if(
        bad,
        err({message: "dot-access-strict"}),
        ok({message: {value: "ok"}})
    )
    result.message.value "updated"
    "completed"
}
probe(false)
probe(false)
probe(true)"#,
            ),
        ];

        for (access, src) in programs {
            let jit =
                compile_and_run_with_std_conf(src, Some(crate::val!({"jit": {"threshold": 1}})));
            let interp =
                compile_and_run_with_std_conf(src, Some(crate::val!({"jit": {"mode": "off"}})));

            for (mode, outcome) in [("jit", &jit), ("interpreter", &interp)] {
                let text = match outcome {
                    Ok(value) => format!("OK:{value:?}"),
                    Err(error) => error.clone(),
                };
                assert!(
                    text.contains("dot-access-strict"),
                    "{mode} {access}: halt must carry the Err payload, got {text}"
                );
                assert!(
                    !text.contains("completed:"),
                    "{mode} {access}: property access consumed an Err without halting: {text}"
                );
            }
        }
    }

    /// A compiled call through a `Fn` parameter calls the parameter, even
    /// when a function elsewhere has the same short name: hot-std's
    /// `filter-keys` takes `predicate`, and `::hot::type/predicate` exists.
    #[test]
    fn jit_call_through_a_parameter_calls_its_value() {
        let src = r#"::u ns
transform fn (x: Any): Any { "the other transform" }

::t ns
apply fn (x: Any, transform: Fn): Any { transform(x) }
probe fn (): Vec {
    [apply(1, (v) { add(v, 1) }), filter-keys({a: 1, b: 2}, ne(%, "b"))]
}
probe()
probe()
probe()"#;
        let expected = crate::val!([2, {"a": 1}]);
        for conf in [
            crate::val!({"jit": {"threshold": 1}}),
            crate::val!({"jit": {"mode": "off"}}),
        ] {
            let out = compile_and_run_with_std_conf(src, Some(conf.clone()))
                .expect("calls through parameters run");
            assert_eq!(out, expected, "with {conf:?}");
        }
    }

    /// A flow whose branches end in a raw scalar and an owned value: the
    /// compiled result must be boxed, or the function declined, never a raw
    /// `true` or `Int` read as a pointer. All three crashed with a JIT
    /// threshold of 1: the prescan took the `eq` and `length` intrinsics for
    /// owned values, and `add`'s kind depends on its operands.
    #[test]
    fn jit_flows_with_mixed_branch_kinds() {
        let src = r#"::t ns
check fn (entries: Vec, prefix: Str, id: Str): Any {
    find-first(entries, (e) {
        and(starts-with(e.key, prefix), eq(e.value.id, id))
    })
}
size-or-label fn (items: Vec, count: Bool): Any {
    if(count, length(items), "none")
}
next-or-label fn (n: Int, more: Bool): Any {
    if(more, add(n, 1), "none")
}
entries [{key: "u1:1", value: {id: "a"}}, {key: "u1:2", value: {id: "b"}}]
probe fn (): Vec {
    [
        check(entries, "u1:", "b"),
        size-or-label([1, 2], true),
        size-or-label([1], false),
        next-or-label(1, true),
        next-or-label(1, false)
    ]
}
probe()
probe()
probe()"#;
        let expected = crate::val!([{"key": "u1:2", "value": {"id": "b"}}, 2, "none", 2, "none"]);
        for conf in [
            crate::val!({"jit": {"threshold": 1}}),
            crate::val!({"jit": {"mode": "off"}}),
        ] {
            let out = compile_and_run_with_std_conf(src, Some(conf.clone()))
                .expect("mixed-kind flows run");
            assert_eq!(out, expected, "with {conf:?}");
        }
    }

    /// A non-tail self-call bound inside a `cond` branch: the compiled call
    /// must read its result as the function's real return kind. The JIT took
    /// the flow's pre-loaded `Null` default for its result, so hot-sql's
    /// placeholder scanner kept only a name's first character.
    #[test]
    fn jit_self_call_reads_the_real_return_kind() {
        let src = r#"::t ns
collect fn (s: Str, i: Int): Map {
    cond {
        gte(i, length(s)) => { {name: "", next: i} }
        ne(slice(s, i, add(i, 1)), " ") => {
            rest collect(s, add(i, 1))
            {name: concat(slice(s, i, add(i, 1)), rest.name), next: rest.next}
        }
        => { {name: "", next: i} }
    }
}
count fn (s: Str, i: Int): Int {
    cond {
        gte(i, length(s)) => { 0 }
        => {
            rest count(s, add(i, 1))
            add(rest, 1)
        }
    }
}
probe fn (): Vec { [collect("name x", 0), count("abc", 0)] }
probe()
probe()
probe()"#;
        let expected = crate::val!([{"name": "name", "next": 4}, 3]);
        for conf in [
            crate::val!({"jit": {"threshold": 1}}),
            crate::val!({"jit": {"mode": "off"}}),
        ] {
            let out = compile_and_run_with_std_conf(src, Some(conf.clone()))
                .expect("self-calls run");
            assert_eq!(out, expected, "with {conf:?}");
        }
    }

    /// Self-recursion compiled on raw values gives the interpreter's results:
    /// `Int`, `Dec` and `Bool` recursion, one that mixes `Int` and `Dec`, a
    /// nested flow whose raw guess falls back, and a return check that passes
    /// or fails.
    #[test]
    fn jit_raw_self_recursion_matches_the_interpreter() {
        let src = r#"::t ns
outcome fn (lazy result: Any): Any {
    forced do result
    if(is-ok(forced), forced, "err")
}
fib fn (n: Int): Int {
    if(lte(n, 1), n, add(fib(sub(n, 1)), fib(sub(n, 2))))
}
halves fn (n: Int): Dec {
    if(lte(n, 0), 0.5, add(halves(sub(n, 1)), 0.5))
}
even-depth fn (n: Int): Bool {
    if(lte(n, 0), true, not(even-depth(sub(n, 1))))
}
mixed fn (n: Int): Any {
    if(lte(n, 0), 0, add(mixed(sub(n, 1)), 0.5))
}
nested fn (n: Int): Int {
    cond {
        lte(n, 1) => { n }
        => { if(lte(n, 3), add(nested(sub(n, 1)), 1), add(nested(sub(n, 2)), 2)) }
    }
}
checked fn (n: Int): Int where gte(%, 0) {
    if(lte(n, 1), n, add(checked(sub(n, 1)), checked(sub(n, 2))))
}
probe fn (): Vec {
    [
        fib(15),
        halves(4),
        even-depth(5),
        mixed(4),
        nested(9),
        checked(15),
        outcome(checked(-1))
    ]
}
probe()
probe()
probe()"#;
        let expected = Val::vec(vec![
            Val::Int(610),
            Val::Dec(fastnum::D256::from(5) / fastnum::D256::from(2)),
            Val::Bool(false),
            Val::Dec(fastnum::D256::from(2)),
            Val::Int(9),
            Val::Int(610),
            Val::from("err"),
        ]);
        for conf in [
            crate::val!({"jit": {"threshold": 1}}),
            crate::val!({"jit": {"mode": "off"}}),
        ] {
            let out = compile_and_run_with_std_conf(src, Some(conf.clone()))
                .expect("recursive functions run");
            assert_eq!(out, expected, "with {conf:?}");
        }
    }

    /// A refinement violation deep in raw self-recursion halts the run when
    /// the caller adds to the result, compiled or not. The JIT used to hand
    /// the Err back up its frames, where a `match` could handle it.
    #[test]
    fn jit_raw_self_recursion_halts_on_a_consumed_violation() {
        let src = r#"::t ns
Small type Int where lte(%, 10)
grow fn (n: Int): Small {
    if(eq(n, 0), 11, add(0, grow(sub(n, 1))))
}
outcome fn (lazy result: Any): Any {
    forced do result
    if(is-ok(forced), forced, "err")
}
warm fn (): Vec {
    map(range(0, 3), (i) { outcome(grow(0)) })
}
warm()
r grow(5)
match r {
    Result.Err => { "handled" }
    _ => { "ok" }
}"#;
        for conf in [
            crate::val!({"jit": {"threshold": 1}}),
            crate::val!({"jit": {"mode": "off"}}),
        ] {
            let out = compile_and_run_with_std_conf(src, Some(conf.clone()));
            let text = match &out {
                Ok(v) => format!("OK:{v:?}"),
                Err(e) => e.clone(),
            };
            assert!(
                text.contains("ConstraintError") && !text.contains("handled"),
                "with {conf:?}, expected a halt on the violation, got {text}"
            );
        }
    }

    /// A `where` on a type declares a hidden predicate function, which must
    /// not become the file's value: `hot run` printed `::t/$where-…`. It
    /// still calls the namespace's own functions, declared before it.
    #[test]
    fn where_predicate_is_never_the_last_value() {
        let src = r#"::t ns
gt fn (a: Int, b: Int): Bool { lte(a, b) }
answer 42
Small type {
    n: Int
}
where gt(%.n, 5)"#;
        assert_eq!(compile_and_run_with_std_conf(src, None), Ok(crate::val!(42)));
    }

    /// A local binding ends with its function call: after `callee` binds a
    /// local `label`, its caller still calls the namespace's `label`. The
    /// local stayed in the namespace, so the call failed with "Function 'x'
    /// not found".
    #[test]
    fn callee_local_does_not_outlive_the_call() {
        let src = r#"::t ns
label fn (s: Str): Str { `[${s}]` }
callee fn (): Str {
    label "x"
    label
}
caller fn (): Str {
    a callee()
    label("hi")
}
caller()"#;
        for conf in [
            crate::val!({"jit": {"threshold": 1}}),
            crate::val!({"jit": {"mode": "off"}}),
        ] {
            assert_eq!(
                compile_and_run_with_std_conf(src, Some(conf.clone())),
                Ok(crate::val!("[hi]")),
                "with {conf:?}"
            );
        }
    }

    /// A top-level function is lexically scoped: `check` reads its
    /// namespace's `limit`, never a caller's parameter or local of that
    /// name. Lookups walked every caller frame, so both callers saw 100.
    #[test]
    fn callee_reads_its_own_scope_not_its_callers() {
        let src = r#"::t ns
limit 10
check fn (v: Int): Bool { lte(v, limit) }
by-param fn (limit: Int): Bool { check(50) }
by-local fn (): Bool {
    limit 100
    check(50)
}
[by-param(100), by-local(), check(5)]"#;
        for conf in [
            crate::val!({"jit": {"threshold": 1}}),
            crate::val!({"jit": {"mode": "off"}}),
        ] {
            assert_eq!(
                compile_and_run_with_std_conf(src, Some(conf.clone())),
                Ok(crate::val!([false, false, true])),
                "with {conf:?}"
            );
        }
    }

    /// A lambda or lazy argument captures an enclosing binding even when a
    /// core function has the same name, as `data` does. Without the
    /// capture, a lambda that `map` calls read the core function instead.
    #[test]
    fn closures_capture_bindings_named_like_core_functions() {
        let src = r#"::t ns
by-param fn (data: Map): Vec { map(keys(data), (key) { get(data, key) }) }
by-local fn (m: Map): Vec {
    data m
    map(keys(data), (key) { get(data, key) })
}
nested fn (ms: Vec): Vec { map(ms, (data) { map(keys(data), (k) { get(data, k) }) }) }
called fn (inc: Fn, xs: Vec): Vec { map(xs, (x) { inc(x) }) }
getter fn (data: Map): Fn { (k) { get(data, k) } }
twice fn (lazy v: Int): Int {
    forced do v
    add(forced, forced)
}
lazy-local fn (): Int {
    data "abc"
    twice(length(data))
}
probe fn (): Vec {
    get-a getter({a: 6})
    [
        by-param({a: 1, b: 2}),
        by-local({a: 3}),
        nested([{a: 4}, {b: 5}]),
        called((x) { mul(x, 10) }, [1, 2]),
        get-a("a"),
        lazy-local()
    ]
}
probe()
probe()"#;
        let expected = crate::val!([[1, 2], [3], [[4], [5]], [10, 20], 6, 6]);
        for conf in [
            crate::val!({"jit": {"threshold": 1}}),
            crate::val!({"jit": {"mode": "off"}}),
        ] {
            assert_eq!(
                compile_and_run_with_std_conf(src, Some(conf.clone())),
                Ok(expected.clone()),
                "with {conf:?}"
            );
        }
    }

    /// A failure is an Err value on every call path, and checking it gives
    /// the same answer bound or not. A bare core call such as `add` used to
    /// halt on the interpreter's fast path while `::hot::math/add` and
    /// compiled code returned the Err.
    #[test]
    fn a_failure_checks_the_same_bound_or_not() {
        let src = r#"::t ns
probe fn (x: Any): Vec {
    a add(x, 1)
    q ::hot::math/add(x, 1)
    d div(1, 0)
    e err("bad")
    [
        is-err(add(x, 1)), is-err(a),
        is-err(::hot::math/add(x, 1)), is-err(q),
        is-err(div(1, 0)), is-err(d),
        is-err(err("bad")), is-err(e),
        if-err(add(x, 1), (m) { "handled" }),
        or(add(x, 1), "default"),
        if(add(x, 1), "yes", "no"),
        length([add(x, 1), 1])
    ]
}
probe("x")
probe("x")"#;
        let expected = crate::val!([
            true, true, true, true, true, true, true, true, "handled", "default", "no", 2
        ]);
        for conf in [
            crate::val!({"jit": {"threshold": 1}}),
            crate::val!({"jit": {"mode": "off"}}),
        ] {
            assert_eq!(
                compile_and_run_with_std_conf(src, Some(conf.clone())),
                Ok(expected.clone()),
                "with {conf:?}"
            );
        }
    }

    /// An inspector looks at a value and catches nothing: `fail()`, and an
    /// Err consumed inside its argument, halt there as anywhere else.
    #[test]
    fn inspectors_never_catch_a_halt() {
        let cases = [
            ("is-err(fail(\"boom\"))", "boom"),
            ("if-err(fail(\"boom\"), (e) { 1 })", "boom"),
            ("is-ok(id(err(\"bad\")))", "Result error: bad"),
            ("is-err(length(err(\"bad\")))", "Result error: bad"),
            ("is-err(map([1], (v) { fail(\"in callback\") }))", "in callback"),
        ];
        for (expr, message) in cases {
            let src = format!(
                "::t ns\nid fn (v: Any): Any {{ v }}\nprobe fn (): Any {{ {expr} }}\nprobe()\nprobe()"
            );
            for conf in [
                crate::val!({"jit": {"threshold": 1}}),
                crate::val!({"jit": {"mode": "off"}}),
            ] {
                let out = compile_and_run_with_std_conf(&src, Some(conf.clone()));
                assert!(
                    out.as_ref().is_err_and(|e| e.contains(message)),
                    "`{expr}` with {conf:?}: expected a halt with {message:?}, got {out:?}"
                );
            }
        }
    }

    /// A parameter declared `Result` receives its argument as it is, however
    /// the function is called: directly, through a HOF, or with `call`. Any
    /// other parameter consumes it, through a HOF too.
    #[test]
    fn result_parameters_receive_results_on_every_call_path() {
        let src = r#"::t ns
describe fn (r: Result): Str { if(is-err(r), "failed", "succeeded") }
count-errs fn (...rest: Result): Int { length(filter(rest, is-err)) }
probe fn (): Vec {
    results map([1, 2], (i) { if(eq(i, 2), err("bad"), i) }, OnErr.Preserve)
    [
        describe(err("x")),
        map(results, describe),
        map(results, (r: Result) { describe(r) }),
        call(describe, [err("y")]),
        count-errs(1, err("a"), err("b"))
    ]
}
probe()
probe()"#;
        let consuming = r#"::t ns
probe fn (): Vec {
    results map([1, 2], (i) { if(eq(i, 2), err("bad"), i) }, OnErr.Preserve)
    map(results, (r) { r })
}
probe()
probe()"#;
        let expected = crate::val!([
            "failed",
            ["succeeded", "failed"],
            ["succeeded", "failed"],
            "failed",
            2
        ]);
        for conf in [
            crate::val!({"jit": {"threshold": 1}}),
            crate::val!({"jit": {"mode": "off"}}),
        ] {
            assert_eq!(
                compile_and_run_with_std_conf(src, Some(conf.clone())),
                Ok(expected.clone()),
                "with {conf:?}"
            );
            let out = compile_and_run_with_std_conf(consuming, Some(conf.clone()));
            assert!(
                out.as_ref()
                    .is_err_and(|e| e.contains("Result error: bad")),
                "an untyped callback parameter consumes an Err, with {conf:?}: {out:?}"
            );
        }
    }

    /// Compiled code reads `OnErr.Preserve` as the variant (it read Null, so
    /// `map` rejected its trailing argument), and its `length`, `is-null`
    /// and `is-some` consume an Err argument like the interpreter's.
    #[test]
    fn compiled_code_reads_variants_and_consumes_errs() {
        let preserve = r#"::t ns
probe fn (): Vec { map([1, 2], (i) { if(eq(i, 2), err("bad"), i) }, OnErr.Preserve) }
probe()
probe()"#;
        for conf in [
            crate::val!({"jit": {"threshold": 1}}),
            crate::val!({"jit": {"mode": "off"}}),
        ] {
            let out = compile_and_run_with_std_conf(preserve, Some(conf.clone()))
                .expect("Preserve keeps the Err slot");
            let Val::Vec(slots) = &out else {
                panic!("expected a Vec with {conf:?}, got {out:?}");
            };
            assert_eq!(slots[0], Val::Int(1), "with {conf:?}");
            assert!(slots[1].is_err(), "with {conf:?}: {out:?}");
            for intrinsic in ["length", "is-null", "is-some"] {
                let src = format!(
                    "::t ns\nprobe fn (v: Any): Any {{ {intrinsic}(v) }}\nprobe([1])\nprobe(err(\"bad\"))"
                );
                let out = compile_and_run_with_std_conf(&src, Some(conf.clone()));
                assert!(
                    out.as_ref()
                        .is_err_and(|e| e.contains("Result error: bad")),
                    "{intrinsic} with {conf:?}: {out:?}"
                );
            }
        }
    }

    /// A lambda captures a local it reads through a pipe. Capture analysis
    /// took `cited |> some(…)` for a binding of `cited`, so a lambda that
    /// compiled code created couldn't find it. (A HOF re-ran the failed
    /// compiled callback in the interpreter, which hid this.)
    #[test]
    fn lambdas_capture_locals_read_through_pipes() {
        let src = r#"::t ns
probe fn (observations: Vec, ids: Vec): Any {
    cited ids |> map(Str)
    observations
        |> filter((observation) {
            cited |> some((id) { eq(id, observation.id) })
        })
}
[probe([{id: "a"}, {id: "b"}], ["a"]), probe([{id: "a"}], [])]"#;
        let expected = crate::val!([[{"id": "a"}], []]);
        for conf in [
            crate::val!({"jit": {"threshold": 1}}),
            crate::val!({"jit": {"mode": "off"}}),
        ] {
            assert_eq!(
                compile_and_run_with_std_conf(src, Some(conf.clone())),
                Ok(expected.clone()),
                "with {conf:?}"
            );
        }
    }

    /// A local function passed to a top-level function keeps its definer's
    /// locals, and the callee's parameter of the same name calls the value
    /// it was given. hot-ai's `fit` passes `item-text` this way.
    #[test]
    fn local_function_passed_to_a_top_level_function_keeps_its_scope() {
        let src = r##"::t ns
outer fn (opts: Map): Vec {
    prefix get(opts, "prefix", "-")
    show fn (item: Any): Str { `${prefix}${item}` }
    apply-all([1, 2], show)
}
apply-all fn (items: Vec, show: Fn): Vec { map(items, (item) { show(item) }) }
probe fn (): Vec { [outer({prefix: "#"}), outer({})] }
probe()
probe()"##;
        let expected = crate::val!([["#1", "#2"], ["-1", "-2"]]);
        for conf in [
            crate::val!({"jit": {"threshold": 1}}),
            crate::val!({"jit": {"mode": "off"}}),
        ] {
            assert_eq!(
                compile_and_run_with_std_conf(src, Some(conf.clone())),
                Ok(expected.clone()),
                "with {conf:?}"
            );
        }
    }

    /// A template consumes each interpolated value's Result, so an Err part
    /// halts compiled code too, and values render as the interpreter renders
    /// them. Compiled templates wrote `Result.Err(…)` into the string and
    /// rendered maps as JSON.
    #[test]
    fn jit_template_halts_on_an_err_part_and_renders_like_the_interpreter() {
        let ok = r#"::t ns
show fn (v: Any): Str { `<${first(v)}|${v}|${{a: 1}}>` }
warm map(range(0, 3), (i) { show([i]) })
show([7])"#;
        let bad = r#"::t ns
show fn (v: Any): Str { `<${first(v)}>` }
warm map(range(0, 3), (i) { show([i]) })
show(5)"#;
        for conf in [
            crate::val!({"jit": {"threshold": 1}}),
            crate::val!({"jit": {"mode": "off"}}),
        ] {
            assert_eq!(
                compile_and_run_with_std_conf(ok, Some(conf.clone())),
                Ok(crate::val!("<7|[7]|{a: 1}>")),
                "with {conf:?}"
            );
            let out = compile_and_run_with_std_conf(bad, Some(conf.clone()));
            assert!(
                out.as_ref()
                    .is_err_and(|e| e.contains("first requires a collection")
                        || e.contains("of `::hot::coll/first` expected Str | Vec, got")),
                "with {conf:?}, expected a halt, got {out:?}"
            );
        }
    }

    /// A local function reads its caller's local by name, called directly
    /// and from a lambda the caller creates. The caller stays on the
    /// interpreter, where that local is in scope: once hot-ai's `fit`
    /// compiled, it failed with "Variable 'field' not found".
    #[test]
    fn jit_local_function_reads_its_callers_locals() {
        let src = r#"::t ns
outer fn (opts: Map): Str {
    field get(opts, "field", "none")
    helper fn (item: Any): Str { `${field}:${item}` }
    direct helper(1)
    via-lambda first(map([2], (n) { helper(n) }))
    `${direct} ${via-lambda}`
}
probe fn (): Vec { [outer({field: "x"}), outer({})] }
probe()
probe()
probe()"#;
        let expected = crate::val!(["x:1 x:2", "none:1 none:2"]);
        for conf in [
            crate::val!({"jit": {"threshold": 1}}),
            crate::val!({"jit": {"mode": "off"}}),
        ] {
            let out = compile_and_run_with_std_conf(src, Some(conf.clone()))
                .expect("local functions run");
            assert_eq!(out, expected, "with {conf:?}");
        }
    }

    /// `cond-all` and `match-all` key their results by branch label. Compiled
    /// code kept the compiler's uniqueness suffix on the label, so a field
    /// such as `result.a` was missing.
    #[test]
    fn jit_collecting_flows_key_results_by_label() {
        let src = r#"::t ns
flags-of fn cond-all (flags: Map) {
    flags.a => a { "a-result" }
    flags.b => b { "b-result" }
    flags.c => c { "c-result" }
}
inline fn (flags: Map): Map {
    cond-all {
        flags.a => a { 1 }
        flags.b => b { 2 }
    }
}
probe fn (): Vec {
    [flags-of({a: true, b: true, c: false}), inline({a: true, b: false})]
}
probe()
probe()
probe()"#;
        let expected = crate::val!([{"a": "a-result", "b": "b-result"}, {"a": 1}]);
        for conf in [
            crate::val!({"jit": {"threshold": 1}}),
            crate::val!({"jit": {"mode": "off"}}),
        ] {
            let out = compile_and_run_with_std_conf(src, Some(conf.clone()))
                .expect("collecting flows run");
            assert_eq!(out, expected, "with {conf:?}");
        }
    }

    /// `div` of two Ints that divides evenly is an Int, as the interpreter
    /// returns it, and a Dec otherwise. Compiled code always made a Dec, so
    /// `eq(div(10, 2), 5)` was false.
    #[test]
    fn jit_int_division_keeps_the_interpreters_type() {
        let src = r#"::t ns
halve fn (a: Int, b: Int): Any { div(a, b) }
probe fn (): Vec {
    [
        halve(10, 2),
        is-int(halve(10, 2)),
        eq(halve(3, 2), 1.5),
        is-dec(halve(3, 2)),
        is-err(halve(1, 0))
    ]
}
probe()
probe()
probe()"#;
        let expected = crate::val!([5, true, true, true, true]);
        for conf in [
            crate::val!({"jit": {"threshold": 1}}),
            crate::val!({"jit": {"mode": "off"}}),
        ] {
            let out = compile_and_run_with_std_conf(src, Some(conf.clone()))
                .expect("division runs");
            assert_eq!(out, expected, "with {conf:?}");
        }
    }

    /// A `fail()` in one of `pmap`'s parallel workers reaches a `contain`
    /// around a compiled caller as the structured Failure. It arrived as
    /// plain text, so `failure.msg` was null.
    #[test]
    fn jit_pmap_halt_keeps_its_failure() {
        let src = r#"::t ns
boom fn (): Any {
    ::hot::coll/pmap(range(0, 200), (x: Int) {
        cond {
            eq(x, 7) => { fail("boom on 7") }
            => { x }
        }
    })
}
probe fn (): Vec {
    attempt ::hot::internal::exec/contain(boom, [])
    failure if-err(attempt, (failure) { failure })
    [is-err(attempt), failure.msg]
}
probe()
probe()
probe()"#;
        let expected = crate::val!([true, "boom on 7"]);
        for conf in [
            crate::val!({"jit": {"threshold": 1}}),
            crate::val!({"jit": {"mode": "off"}}),
        ] {
            let out = compile_and_run_with_std_conf(src, Some(conf.clone()))
                .expect("contained pmap halts run");
            assert_eq!(out, expected, "with {conf:?}");
        }
    }

    /// A body returning `All<Vec>` or `All<Map>` collects its bindings. The
    /// compiled version returned an empty collection.
    #[test]
    fn jit_collecting_serial_bodies() {
        let src = r#"::t ns
values fn (): All<Vec> {
    a 1
    b 2
}
named fn (): All<Map> {
    a 1
    b 2
}
probe fn (): Vec { [values(), named()] }
probe()
probe()
probe()"#;
        let expected = crate::val!([[1, 2], {"a": 1, "b": 2}]);
        for conf in [
            crate::val!({"jit": {"threshold": 1}}),
            crate::val!({"jit": {"mode": "off"}}),
        ] {
            let out = compile_and_run_with_std_conf(src, Some(conf.clone()))
                .expect("collecting bodies run");
            assert_eq!(out, expected, "with {conf:?}");
        }
    }

    /// `where` checks give the same results compiled as interpreted: a
    /// parameter, a predicate call, a return check, a precondition, a
    /// conversion that stays on the interpreter, and arguments a compiled
    /// caller proves.
    #[test]
    fn jit_where_checks_match_the_interpreter() {
        let src = r#"::t ns
Port type Int where between(%, 1, 65535)
Score type Int where between(%, 0, 100)
Ratio type Dec where gte(%, 0)

dynamic fn (value: Any): Any { value }
outcome fn (lazy result: Any): Any {
    forced do result
    if(is-ok(forced), forced, "err")
}
open fn (port: Port): Int { port }
named fn (label: Str where gt(length(%), 0)): Str { label }
delay fn (attempt: Int where between(%, 1, 10)): Int where lte(%, 30000) {
    mul(mul(attempt, attempt), 1000)
}
withdraw fn (amount: Int, balance: Int)
    where lte(%.amount, %.balance)
    : Int
{
    sub(balance, amount)
}
ratio fn (r: Ratio): Ratio { r }
total fn (scores: Vec<Score>): Int { reduce(scores, add(%1, %2), 0) }
middle fn (scores: Vec<Score>): Int { total(scores) }
probe fn (): Vec {
    [
        outcome(open(80)),
        outcome(open(dynamic(70000))),
        outcome(named("a")),
        outcome(named(dynamic(""))),
        outcome(delay(3)),
        outcome(delay(dynamic(6))),
        outcome(delay(dynamic(0))),
        outcome(withdraw(10, 100)),
        outcome(withdraw(dynamic(150), 100)),
        outcome(ratio(5)),
        outcome(middle([1, 2, 3])),
        outcome(middle(dynamic([1, 200])))
    ]
}
probe()
probe()
probe()"#;

        let jit = compile_and_run_with_std_conf(src, Some(crate::val!({"jit": {"threshold": 1}})))
            .expect("compiled checks");
        let interp =
            compile_and_run_with_std_conf(src, Some(crate::val!({"jit": {"mode": "off"}})))
                .expect("interpreted checks");
        let expected = Val::vec(vec![
            Val::Int(80),
            Val::from("err"),
            Val::from("a"),
            Val::from("err"),
            Val::Int(9000),
            Val::from("err"),
            Val::from("err"),
            Val::Int(90),
            Val::from("err"),
            Val::Dec(fastnum::D256::from(5)),
            Val::Int(6),
            Val::from("err"),
        ]);
        assert_eq!(interp, expected, "interpreter");
        assert_eq!(jit, expected, "compiled");
    }

    /// A local function bound in a flow branch or flow body gets its
    /// arguments, compiled or not. The parser took `minus (a, b) { … }` there
    /// for a call to `minus` with `a` and `b`, so `a` was "not found".
    #[test]
    fn local_functions_bound_in_flows_run() {
        let src = r#"::t ns
countdown fn (n: Int): Int {
    cond {
        lte(n, 1) => { n }
        => {
            minus (a, b) { sub(a, b) }
            minus(countdown(sub(n, 1)), 1)
        }
    }
}
arm fn (n: Int): Int {
    match n {
        1 => { 0 }
        _ => {
            twice (x) { mul(x, 2) }
            twice(n)
        }
    }
}
steps fn (n: Int): Int {
    total serial {
        inc (x) { add(x, 1) }
        inc(n)
    }
    total
}
probe fn (): Vec { [countdown(5), arm(3), steps(4)] }
probe()
probe()
probe()"#;
        let expected = crate::val!([-3, 6, 5]);
        for conf in [
            crate::val!({"jit": {"threshold": 1}}),
            crate::val!({"jit": {"mode": "off"}}),
        ] {
            let out = compile_and_run_with_std_conf(src, Some(conf.clone()))
                .expect("local functions run");
            assert_eq!(out, expected, "with {conf:?}");
        }
    }

    #[test]
    fn tagged_metadata_names_resolve_in_the_payload() {
        let src = r#"::t ns
probe fn (): Vec {
    with-val from-json("{\"$type\":\"::my-types/A\",\"$val\":{\"$val\":{\"c\":1}}}")
    shallow from-json("{\"$type\":\"::my-types/A\",\"$val\":{\"c\":1}}")
    set-val from-json("{\"$type\":\"::my-types/A\",\"$val\":{\"c\":1}}")
    set-type from-json("{\"$type\":\"::my-types/A\",\"$val\":{\"c\":1}}")
    with-type from-json("{\"$type\":\"::my-types/A\",\"$val\":{\"$type\":\"payload-type\"}}")
    val-key "$val"

    before [with-val.$val.c, with-val[val-key].c, is-null(shallow.$val), with-type.$type]
    set-val.$val {c: 2}
    set-type.$type "payload-type"

    [before[0], before[1], before[2], before[3], set-val.$val.c, set-type.$type]
}
probe()
probe()
probe()"#;

        let jit = compile_and_run_with_std_conf(src, Some(crate::val!({"jit": {"threshold": 1}})))
            .expect("JIT tagged payload field access");
        let interp =
            compile_and_run_with_std_conf(src, Some(crate::val!({"jit": {"mode": "off"}})))
                .expect("interpreter tagged payload field access");
        let expected = crate::val!([1, 1, true, "payload-type", 2, "payload-type"]);

        assert_eq!(interp, expected, "interpreter must resolve metadata-shaped names in the payload");
        assert_eq!(jit, expected, "JIT must resolve metadata-shaped names in the payload");
    }

    #[test]
    fn foreign_tagged_map_with_siblings_stays_an_ordinary_map() {
        let src = r#"::t ns
probe fn (): Vec {
    flat from-json("{\"$type\":\"::foreign/A\",\"n\":2}")
    flat.$val {c: 3}
    metadata from-json("{\"$type\":\"::foreign/B\",\"$val\":1,\"$metadata\":{\"source\":\"foreign\"}}")
    [flat.n, flat.$val.c, metadata.$val, metadata.$metadata.source]
}
probe()
probe()
probe()"#;

        let jit = compile_and_run_with_std_conf(src, Some(crate::val!({"jit": {"threshold": 1}})))
            .expect("JIT foreign tagged-looking map assignment");
        let interp =
            compile_and_run_with_std_conf(src, Some(crate::val!({"jit": {"mode": "off"}})))
                .expect("interpreter foreign tagged-looking map assignment");
        let expected = crate::val!([2, 3, 1, "foreign"]);
        assert_eq!(interp, expected);
        assert_eq!(jit, expected);
    }

    #[test]
    fn tagged_unit_variant_metadata_is_hidden_from_source_fields() {
        let read_src = r#"::t ns
Choice enum { A }
probe fn (): Vec {
    value Choice.A
    external from-json("{\"$type\":\"::external/Status.Ready\"}")
    type-key "$type"
    val-key "$val"
    [
        value.$type,
        value[type-key],
        value.$val,
        value[val-key],
        external.$type,
        external[type-key],
        external.$val,
        external[val-key],
        is-type(value, Choice.A)
    ]
}
probe()
probe()
probe()"#;

        let jit = compile_and_run_with_std_conf(
            read_src,
            Some(crate::val!({"jit": {"threshold": 1}})),
        )
        .expect("JIT unit variant metadata access");
        let interp = compile_and_run_with_std_conf(
            read_src,
            Some(crate::val!({"jit": {"mode": "off"}})),
        )
        .expect("interpreter unit variant metadata access");
        let expected = crate::val!([null, null, null, null, null, null, null, null, true]);
        assert_eq!(interp, expected, "interpreter must hide unit variant metadata");
        assert_eq!(jit, expected, "JIT must hide unit variant metadata");

        let write_programs = [
            (
                "payload type field",
                r#"::t ns
Choice enum { A }
probe fn () {
    value Choice.A
    value.$type "payload-type"
    [is-type(value, Choice.A), value.$type]
}
probe()
probe()
probe()"#,
            ),
            (
                "nested payload value field",
                r#"::t ns
Choice enum { A }
probe fn () {
    value Choice.A
    value.$val.c 1
    [is-type(value, Choice.A), value.$val.c]
}
probe()
probe()
probe()"#,
            ),
        ];

        for (access, src) in write_programs {
            let jit = compile_and_run_with_std_conf(
                src,
                Some(crate::val!({"jit": {"threshold": 1}})),
            )
            .unwrap_or_else(|error| panic!("JIT {access} assignment failed: {error}"));
            let interp = compile_and_run_with_std_conf(
                src,
                Some(crate::val!({"jit": {"mode": "off"}})),
            )
            .unwrap_or_else(|error| panic!("interpreter {access} assignment failed: {error}"));
            let expected = if access == "payload type field" {
                crate::val!([true, "payload-type"])
            } else {
                crate::val!([true, 1])
            };
            assert_eq!(interp, expected, "interpreter {access} must write the payload");
            assert_eq!(jit, expected, "JIT {access} must write the payload");
        }
    }

    #[test]
    fn custom_struct_fields_remain_direct() {
        let src = r#"::t ns
Profile type {name: Str}
probe fn (): Vec {
    value Profile({name: "Ada"})
    value.name "Grace"
    [value.name, is-type(value, Profile)]
}
probe()
probe()
probe()"#;

        let jit = compile_and_run_with_std_conf(src, Some(crate::val!({"jit": {"threshold": 1}})))
            .expect("JIT custom struct field access");
        let interp =
            compile_and_run_with_std_conf(src, Some(crate::val!({"jit": {"mode": "off"}})))
                .expect("interpreter custom struct field access");
        let expected = crate::val!(["Grace", true]);
        assert_eq!(interp, expected, "interpreter must keep struct fields direct");
        assert_eq!(jit, expected, "JIT must keep struct fields direct");
    }

    #[test]
    fn dynamic_deep_assignment_updates_maps_and_vectors() {
        let src = r#"::t ns
probe fn (): Vec {
    record {name: "Ada"}
    field "name"
    record[field] "Grace"

    items [{name: "first"}, {name: "second"}]
    index 1
    items[index].name "updated"

    record["title"] "Engineer"
    [record, items, record.name, record.title, items[0].name, items[1].name]
}
probe()
probe()
probe()"#;

        let jit = compile_and_run_with_std_conf(src, Some(crate::val!({"jit": {"threshold": 1}})))
            .expect("JIT dynamic deep assignment");
        let interp =
            compile_and_run_with_std_conf(src, Some(crate::val!({"jit": {"mode": "off"}})))
                .expect("interpreter dynamic deep assignment");
        let expected = crate::val!([
            {"name": "Grace", "title": "Engineer"},
            [{"name": "first"}, {"name": "updated"}],
            "Grace",
            "Engineer",
            "first",
            "updated"
        ]);
        assert_eq!(interp, expected, "interpreter dynamic deep assignment");
        assert_eq!(jit, expected, "JIT dynamic deep assignment");
    }

    #[test]
    fn deep_assignment_creates_and_grows_vectors_in_both_engines() {
        let src = r#"::t ns
probe fn (): Vec {
    literal {}
    literal.rows[0].host "api"

    dynamic {rows: []}
    index 3
    dynamic.rows[index].host "worker"

    [literal, dynamic]
}
probe()
probe()
probe()"#;

        let jit = compile_and_run_with_std_conf(src, Some(crate::val!({"jit": {"threshold": 1}})))
            .expect("JIT deep vector creation");
        let interp =
            compile_and_run_with_std_conf(src, Some(crate::val!({"jit": {"mode": "off"}})))
                .expect("interpreter deep vector creation");
        let expected = crate::val!([
            {"rows": [{"host": "api"}]},
            {"rows": [null, null, null, {"host": "worker"}]}
        ]);
        assert_eq!(interp, expected);
        assert_eq!(jit, expected);
    }

    #[test]
    fn dynamic_deep_assignment_requires_an_existing_collection_parent() {
        let src = r#"::t ns
probe fn (): Map {
    data {}
    index 0
    data.rows[index].host "worker"
    data
}
probe()"#;

        for (mode, conf) in [
            ("jit", crate::val!({"jit": {"threshold": 1}})),
            ("interpreter", crate::val!({"jit": {"mode": "off"}})),
        ] {
            let error = compile_and_run_with_std_conf(src, Some(conf))
                .expect_err("missing dynamic collection parent must fail");
            assert!(
                error.contains("dynamic") || error.contains("Null"),
                "{mode}: unexpected error: {error}"
            );
        }
    }

    #[test]
    fn lazy_result_evaluation_propagates_assignment_errors_without_panicking() {
        let src = r#"::t ns
rewrite fn (): Any {
    failure err({message: "original lazy error"})
    failure.message "rewritten"
    failure
}
inspect fn match (result: Result): Str {
    Result.Ok => { "ok" }
    Result.Err => { "err" }
}
inspect(rewrite())"#;

        for (mode, conf) in [
            ("jit", crate::val!({"jit": {"threshold": 1}})),
            ("interpreter", crate::val!({"jit": {"mode": "off"}})),
        ] {
            let error = compile_and_run_with_std_conf(src, Some(conf))
                .expect_err("assignment through lazy Result.Err must propagate");
            assert!(error.contains("original lazy error"), "{mode}: {error}");
            assert!(!error.contains("channel closed"), "{mode}: {error}");
        }
    }

    #[test]
    fn jit_and_interpreter_halt_on_missing_variable_in_dynamic_deep_assign() {
        // LoadVar must stay strict in the compiled tier: a dynamic deep
        // assignment to a fresh (unbound) variable halts the interpreter with
        // "Variable not found"; the JIT lookup helper previously materialized
        // Null and let the assignment succeed.
        let src = r#"::t ns
probe fn (n: Int): Map {
    k "a"
    fresh[k] n
    fresh
}
probe(1)
probe(2)
probe(3)"#;

        for (mode, conf) in [
            ("jit", crate::val!({"jit": {"threshold": 1}})),
            ("interpreter", crate::val!({"jit": {"mode": "off"}})),
        ] {
            let error = compile_and_run_with_std_conf(src, Some(conf))
                .expect_err("unbound dynamic deep-assign target must halt");
            assert!(
                error.contains("Variable 'fresh' not found (unified lookup)"),
                "{mode}: {error}"
            );
            assert!(!error.contains("Result error"), "{mode}: {error}");
        }
    }

    #[test]
    fn jit_and_interpreter_property_halt_messages_match() {
        // Property halts from a compiled frame previously surfaced with an
        // extra "Result error:" wrapper the interpreter does not add. Warm
        // the function with valid calls so the final one runs compiled.
        let src = r#"::t ns
probe fn (i: Int): Vec {
    v [1, 2]
    v[i] 9
    v
}
probe(0)
probe(0)
probe(0)
probe(-1)"#;

        let jit = compile_and_run_with_std_conf(src, Some(crate::val!({"jit": {"threshold": 1}})))
            .expect_err("negative dynamic index must halt under JIT");
        let interp =
            compile_and_run_with_std_conf(src, Some(crate::val!({"jit": {"mode": "off"}})))
                .expect_err("negative dynamic index must halt interpreted");
        // Same user-visible message in both engines: no extra
        // "Result error:" wrapper from the compiled tier.
        let expected = "Vector index cannot be negative: -1";
        assert!(interp.contains(expected), "{interp}");
        assert!(jit.contains(expected), "{jit}");
        assert!(!jit.contains("Result error"), "{jit}");
    }

    #[test]
    fn captured_halt_does_not_mask_later_halts() {
        // A halt consumed by is-err (lazy capture boundary) must clear the
        // VM failure state: previously the stale state made every later
        // compiled-frame boundary treat its own halt as pre-existing and
        // suppress it, so the program continued where the interpreter halts.
        let src = r#"::t ns
trap fn (): Int {
    r err("masked-halt-probe")
    r.k 5
    9
}
first is-err(trap())
boom trap()
"never-reached""#;

        for (mode, conf) in [
            ("jit", crate::val!({"jit": {"threshold": 1}})),
            ("interpreter", crate::val!({"jit": {"mode": "off"}})),
        ] {
            let error = compile_and_run_with_std_conf(src, Some(conf))
                .expect_err("halt after a captured halt must still propagate");
            assert!(error.contains("masked-halt-probe"), "{mode}: {error}");
        }
    }

    #[test]
    fn serial_flow_deep_path_assignment_updates_the_root() {
        let src = r#"::t ns
probe fn (): Map {
    st {a: {b: 1}}
    r serial {
        st.a.b 99
        st
    }
    r
}
probe()
probe()
probe()"#;

        let jit = compile_and_run_with_std_conf(src, Some(crate::val!({"jit": {"threshold": 1}})))
            .expect("JIT serial-flow deep assignment");
        let interp =
            compile_and_run_with_std_conf(src, Some(crate::val!({"jit": {"mode": "off"}})))
                .expect("interpreter serial-flow deep assignment");
        let expected = crate::val!({"a": {"b": 99}});
        assert_eq!(interp, expected);
        assert_eq!(jit, expected);
    }

    #[test]
    fn parallel_flow_rejects_deep_path_assignment() {
        // Parallel branches are independent slots keyed by name; a deep-path
        // write into an existing binding has no defined order. Previously the
        // path was silently dropped and the root rebound to the bare value.
        let src = r#"::t ns
probe fn (): Map {
    st {a: {b: 1}}
    r parallel {
        st.a.b 99
        other 5
    }
    r
}
probe()"#;

        let error = compile_and_run_with_std_conf(src, None)
            .expect_err("deep-path assignment in parallel must be rejected");
        assert!(error.contains("parallel flow"), "{error}");
    }

    #[test]
    fn serial_fn_body_deep_path_assignment_updates_the_root() {
        // The flow-body parser previously split `st.a n` into two auto-named
        // slots, silently dropping the write in `fn serial` bodies.
        let src = r#"::t ns
probe fn serial (n: Int) {
    st {a: 1}
    st.a n
    st
}
probe(9)
probe(9)
probe(9)"#;

        let jit = compile_and_run_with_std_conf(src, Some(crate::val!({"jit": {"threshold": 1}})))
            .expect("JIT fn-serial deep assignment");
        let interp =
            compile_and_run_with_std_conf(src, Some(crate::val!({"jit": {"mode": "off"}})))
                .expect("interpreter fn-serial deep assignment");
        let expected = crate::val!({"a": 9});
        assert_eq!(interp, expected);
        assert_eq!(jit, expected);
    }

    #[test]
    fn parallel_fn_body_rejects_deep_path_assignment() {
        // Same parser path as above: `fn parallel` bodies previously
        // decomposed the write into auto-named slots (silent data loss)
        // instead of reaching the compiler's rejection.
        for src in [
            r#"::t ns
probe fn parallel (n: Int) {
    st {a: 1}
    st.a n
}
probe(3)"#,
            r#"::t ns
probe fn parallel (n: Int) {
    st [1, 2, 3]
    st[0] n
}
probe(3)"#,
        ] {
            let error = compile_and_run_with_std_conf(src, None)
                .expect_err("deep-path assignment in fn parallel must be rejected");
            assert!(error.contains("parallel flow"), "{error}");
        }
    }

    #[test]
    fn dynamic_string_key_assignment_requires_an_existing_parent() {
        // Int keys already errored on a missing parent; string keys silently
        // materialized a Map, contradicting the documented rule that a
        // dynamic segment's parent must already exist.
        let src = r#"::t ns
probe fn (): Map {
    data {}
    key "x"
    data.child[key] 5
    data
}
probe()"#;

        for (mode, conf) in [
            ("jit", crate::val!({"jit": {"threshold": 1}})),
            ("interpreter", crate::val!({"jit": {"mode": "off"}})),
        ] {
            let error = compile_and_run_with_std_conf(src, Some(conf))
                .expect_err("missing dynamic parent must fail for string keys");
            assert!(
                error.contains("parent collection must already exist"),
                "{mode}: {error}"
            );
        }
    }

    #[test]
    fn deep_path_assignment_keeps_the_root_type_for_collection_calls() {
        // A namespace-scope deep-path assignment previously re-registered the
        // root's type from the assigned value (Vec -> Int), failing later
        // collection calls with a span-less compile-time type mismatch.
        let src = r#"::t ns
ports [4680]
ports[3] 4683
length(ports)"#;

        let result = compile_and_run_with_std_conf(src, None)
            .expect("collection call after ns-scope deep assignment");
        assert_eq!(result, Val::Int(4));
    }

    #[test]
    fn jit_flow_result_does_not_steal_constant_refcounts() {
        // A conditional whose branches are constant-backed OwnedVals: the
        // flow result register must take a fresh clone rather than the baked
        // constant's refcount, or the return/cleanup/decode sequence frees
        // the constant after one compiled call (heap corruption on the next).
        let src = r#"::t ns
k fn (n: Int): Str { if(gt(n, 1), "t", "f") }
a k(1)
b k(2)
k(7)"#;
        let out = compile_and_run_with_std_conf(
            src,
            Some(crate::val!({"jit": {"threshold": 1}})),
        )
        .expect("JIT constant-backed flow result");
        assert_eq!(out, Val::from("t"), "third call must still see the constant alive");
    }

    /// and/or compile to nested cond flows (try_compile_inline_and_or); under
    /// the JIT the skipped side must never evaluate — its fail() would halt
    /// the run — and the value semantics (first falsy / first truthy / last
    /// value, Err falsy) must match the interpreter exactly.
    #[test]
    fn jit_and_or_short_circuit_semantics() {
        let src = r#"::t ns
guard fn (x: Any): Any {
    and(is-map(x), get(x, "k"))
}
chain fn (): Vec {
    a and(false, fail("and must not reach arg 2"))
    b or(true, fail("or must not reach arg 2"))
    c and(1, 2, 3)
    d or(null, 0, fail("or must stop at 0"))
    e guard("not-a-map")
    g or(null, 42)
    h if-err(and(err("efirst"), true), (err-val) { `err:${err-val}` })
    [a, b, c, d, e, g, h]
}
chain()
chain()
chain()"#;
        let jit = compile_and_run_with_std_conf(src, Some(crate::val!({"jit": {"threshold": 1}})))
            .expect("JIT and/or run");
        let interp =
            compile_and_run_with_std_conf(src, Some(crate::val!({"jit": {"mode": "off"}})))
                .expect("interpreter and/or run");
        assert_eq!(jit, interp, "JIT/interpreter parity for and/or");
        let expected = crate::val!([false, true, 3, 0, false, 42, "err:efirst"]);
        assert_eq!(jit, expected, "and/or value semantics under JIT");
    }

    /// Bare-reference pipe stages synthesize a zero-arg call and must wrap
    /// the piped value in a lazy thunk when the target's first parameter is
    /// lazy, so Result values reach the Result-aware inspectors — under the
    /// JIT exactly as in the interpreter.
    #[test]
    fn jit_pipe_bare_ref_honors_lazy_first_param() {
        let src = r#"::t ns
probe fn (flag: Bool): Vec {
    v if(flag, err("piped"), ok(7))
    e v |> is-err
    o v |> is-ok
    q v |> ::hot::type/is-err
    [e, o, q]
}
run fn (): Vec {
    [probe(true), probe(false), probe(true)]
}
run()
run()
run()"#;
        let jit = compile_and_run_with_std_conf(src, Some(crate::val!({"jit": {"threshold": 1}})))
            .expect("JIT piped lazy-param run");
        let interp =
            compile_and_run_with_std_conf(src, Some(crate::val!({"jit": {"mode": "off"}})))
                .expect("interpreter piped lazy-param run");
        assert_eq!(jit, interp, "JIT/interpreter parity for piped lazy params");
        let expected = crate::val!([[true, false, true], [false, true, false], [true, false, true]]);
        assert_eq!(jit, expected, "piped Result values reach the inspectors under JIT");
    }

    /// The strict-argument law under JIT-lowered arithmetic: an Err flowing
    /// into `add` must halt with the Err's own payload — never reach the
    /// native (whose "add requires numbers" would mean the law was skipped)
    /// — and the halt must abort BOTH the halting frame and its caller.
    /// The completion markers make any leak visible in the outcome: if the
    /// frame or caller kept executing past the halt, the run would succeed
    /// with the marker string instead of failing with the payload.
    #[test]
    fn jit_pipe_strict_target_halts_with_payload() {
        let src = r#"::t ns
f fn (flag: Bool): Str {
    v if(flag, err("pipe-strict"), 1)
    x v |> add(1)
    "f-completed"
}
caller fn (flag: Bool): Str {
    f(flag)
    "caller-completed"
}
caller(false)
caller(false)
caller(true)"#;
        let describe = |outcome: &Result<Val, String>| -> String {
            match outcome {
                Ok(v) => format!("OK:{v:?}"),
                Err(e) => e.clone(),
            }
        };
        let jit = compile_and_run_with_std_conf(src, Some(crate::val!({"jit": {"threshold": 1}})));
        let interp =
            compile_and_run_with_std_conf(src, Some(crate::val!({"jit": {"mode": "off"}})));
        for (mode, outcome) in [("jit", &jit), ("interpreter", &interp)] {
            let text = describe(outcome);
            assert!(
                text.contains("pipe-strict"),
                "{mode}: halt must carry the Err payload, got {text}"
            );
            assert!(
                !text.contains("add requires numbers"),
                "{mode}: the Err reached the native — strict-argument law skipped: {text}"
            );
            assert!(
                !text.contains("f-completed"),
                "{mode}: the halting frame continued executing: {text}"
            );
            assert!(
                !text.contains("caller-completed"),
                "{mode}: the caller continued past the halt: {text}"
            );
        }
    }

    /// The strict-argument law under JIT-lowered comparisons: bare-bool
    /// helpers can't carry a halt in-band, so the emitted sentinel check
    /// must abort the frame with the Err payload instead of letting the
    /// comparison read as false — and the halt must propagate through the
    /// caller boundary rather than dying at the frame edge. Completion
    /// markers turn any leak (frame or caller continuing) into a visible
    /// success that the assertions reject.
    #[test]
    fn jit_cmp_strict_operand_halts_with_payload() {
        for op in ["gt(v, 0)", "lt(v, 9)", "eq(v, 1)", "gte(v, 0)"] {
            let src = format!(
                r#"::t ns
f fn (flag: Bool): Str {{
    v if(flag, err("cmp-strict"), 1)
    x {op}
    "f-completed"
}}
caller fn (flag: Bool): Str {{
    f(flag)
    "caller-completed"
}}
caller(false)
caller(false)
caller(true)"#
            );
            for (mode, conf) in [
                ("jit", crate::val!({"jit": {"threshold": 1}})),
                ("interpreter", crate::val!({"jit": {"mode": "off"}})),
            ] {
                let out = compile_and_run_with_std_conf(&src, Some(conf));
                let text = match &out {
                    Ok(v) => format!("OK:{v:?}"),
                    Err(e) => e.clone(),
                };
                assert!(
                    text.contains("cmp-strict"),
                    "{op} ({mode}): halt must carry the Err payload, got {text}"
                );
                assert!(
                    !text.contains("f-completed"),
                    "{op} ({mode}): the halting frame continued executing: {text}"
                );
                assert!(
                    !text.contains("caller-completed"),
                    "{op} ({mode}): the caller continued past the halt: {text}"
                );
            }
        }
    }

    /// A strict halt inside a deferred parallel binding must abort the frame
    /// via the sentinel check in emit_deferred_var_expr — before the fix the
    /// sentinel (2) flowed into set_element as a pointer and crashed the
    /// process. The constant markers catch both the crash (test dies) and
    /// any continuation leak.
    #[test]
    fn jit_deferred_parallel_binding_halt() {
        let src = r#"::t ns
f fn (flag: Bool): Map {
    parallel {
        a add(if(flag, err("deferred-boom"), 1), 1)
        b 2
    }
}
caller fn (flag: Bool): Str {
    f(flag)
    "caller-completed"
}
caller(false)
caller(false)
caller(true)"#;
        for (mode, conf) in [
            ("jit", crate::val!({"jit": {"threshold": 1}})),
            ("interpreter", crate::val!({"jit": {"mode": "off"}})),
        ] {
            let out = compile_and_run_with_std_conf(src, Some(conf));
            let text = match &out {
                Ok(v) => format!("OK:{v:?}"),
                Err(e) => e.clone(),
            };
            assert!(
                text.contains("deferred-boom"),
                "{mode}: halt must carry the Err payload, got {text}"
            );
            assert!(
                !text.contains("caller-completed"),
                "{mode}: the caller continued past the halt: {text}"
            );
        }
    }

    /// The interpreter, the VM's default and code compiled from the first
    /// call give the same value, or the same failure, for `source`.
    fn same_in_every_jit_mode(source: &str) -> Result<Val, String> {
        // A failure's message, without where the interpreter stopped.
        let run = |conf: Option<Val>| {
            compile_and_run_with_std_conf(source, conf)
                .map_err(|err| err.split(", location:").next().unwrap_or("").to_string())
        };
        let interpreted = run(Some(val!({"jit": {"mode": "disabled"}})));
        let default = run(None);
        let compiled = run(Some(val!({"jit": {"threshold": 1}})));
        assert_eq!(default, interpreted, "default vs interpreted for:\n{source}");
        assert_eq!(compiled, interpreted, "compiled vs interpreted for:\n{source}");
        interpreted
    }

    // The interpreter gave an Err and went on, where compiled code halted.
    #[test]
    fn calling_an_enum_by_its_name_halts_in_every_mode() {
        for call in [
            "::hot::type/Result(v)",
            "add(1, ::hot::type/Result(v))",
            "[::hot::type/Result(v), 1]",
        ] {
            let source = format!("::t ns\nf fn (v: Any): Any {{ {call} }}\nf(1)");
            let err = same_in_every_jit_mode(&source).expect_err("an enum can't be called");
            assert!(err.contains("'::hot::type/Result' is an enum"), "{call}: {err}");
        }
    }

    // Compiled code keeps its locals out of the VM's scopes, where
    // `meta/get` looks for the one it is given.
    #[test]
    fn meta_of_a_local_reads_the_same_in_every_mode() {
        let source = r#"::t ns
noted fn (): Any { v meta {doc: "a note"} 5 ::hot::meta/get(v) }
plain fn (): Any { v 5 ::hot::meta/get(v) }
param fn (v: Int): Any { ::hot::meta/get(v) }
later fn (): Any { v meta ["x"] 5 first(map([1], (i) { ::hot::meta/get(v) })) }
own fn (): Any { first(map([1], (i) { w meta ["y"] i ::hot::meta/get(w) })) }
by-name fn (v: Int): Any { ::hot::meta/get("v") }
meta-of ::hot::meta/get
aliased fn (n: Int): Any { v add(n, 1) meta-of("v") }
tagged meta ["z"] fn (): Int { 1 }
typed fn (): Any { ::hot::meta/get({"$type": "::hot::type/Fn", "$val": "::t/tagged"}) }
all fn (): Vec {
    [
        noted(), plain().type, param(7).name, later(), own(),
        by-name(7).name, aliased(7).name, typed(),
    ]
}
first(map(range(3), (i) { all() }))
"#;
        assert_eq!(
            same_in_every_jit_mode(source),
            Ok(val!([{"doc": "a note"}, "Int", "v", ["x"], ["y"], "v", "v", ["z"]]))
        );
    }

    // Compiled code took a Dec overflow for impossible, so its Err was given
    // back by the function that computed it, or passed to the next, rather
    // than halting where it was used.
    #[test]
    fn a_dec_overflow_is_used_the_same_in_every_mode() {
        let run = |body: &str| {
            same_in_every_jit_mode(&format!(
                r#"::t ns
grow fn (n: Int): Dec {{ reduce(range(n), (a, i) {{ mul(a, a) }}, 2.0) }}
square fn (p: Dec): Dec {{ mul(p, p) }}
more fn (p: Dec): Dec {{ add(p, 1.5) }}
after fn (p: Dec): Dec {{ more(mul(p, p)) }}
deep fn (k: Int, p: Dec): Dec {{ v deep(sub(k, 1), mul(p, p)) 1.5 }}
f fn (p: Dec): Any {{ {body} }}
big grow(16)
fits map(range(3), (i) {{ f(2.0) }})
f(big)
"#
            ))
        };
        for halts in [
            "more(mul(p, p))",
            "v more(mul(p, p)) 1.5",
            "v more(square(p)) 1.5",
            "v after(p) 1.5",
            "[after(p)]",
            "is-err(after(p))",
            "add(after(p), 1)",
            "v add(mul(p, p), 1.0) 1.5",
            "add(mul(p, p), mul(2, 3))",
        ] {
            let err = run(halts).expect_err("the overflow's Err is consumed");
            assert!(err.contains("Decimal overflow"), "{halts}: {err}");
        }
        for kept in ["is-err(mul(p, p))", "is-err(square(p))", "v mul(p, p) is-err(v)"] {
            assert_eq!(run(kept), Ok(val!(true)), "{kept}");
        }
        // Which of two overflows halts shows in the message.
        let ints_first = r#"::t ns
f fn (n: Int, p: Dec): Any { add(mul(n, n), mul(p, p)) }
fits map(range(3), (i) { f(2, 2.0) })
f(9000000000000000000, reduce(range(16), (a, i) { mul(a, a) }, 2.0))
"#;
        let err = same_in_every_jit_mode(ints_first).expect_err("the first Err halts");
        assert!(err.contains("Integer overflow"), "{err}");
    }

    #[test]
    fn a_function_is_found_at_its_own_source() {
        let source = r#"::t ns
split fn (x: Any): Any { x }

  aside fn (): Int { 1 }
at fn (s: Any): Vec { [s.line, s.column] }
[
    at(source(split)), at(source("::t/aside")), at(source("aside")),
    at(source(aside)), at(source("::t/none")), at(source("no-such-name")),
    source(::hot::str/split).line, source("::t/split").line,
    at(source({"$type": "::hot::type/Fn", "$val": "::t/aside"})),
]
"#;
        let value = compile_and_run_with_std_ast(source).expect("the program runs");
        let Val::Vec(found) = &value else { panic!("{value:?}") };
        assert_eq!(found[0], val!([2, 1]));
        assert_eq!(found[1], val!([4, 3]));
        assert_eq!(found[1], found[2]);
        assert_eq!(found[1], found[3]);
        assert_eq!(found[4], val!([(Val::Null), (Val::Null)]));
        assert_eq!(found[4], found[5]);
        assert_ne!(found[6], found[7]);
        assert_eq!(found[8], found[1], "a typed function names one too");
    }

    // Compiled `add` and the like refused a numeric newtype's value, which
    // hot-std's function unwraps at its parameter, and reported the native's
    // refusal rather than the sum.
    #[test]
    fn compiled_arithmetic_takes_numeric_newtypes() {
        let source = r#"::t ns
Meters type Int
Cash type Dec
f fn (x: Meters): Vec {
    [add(x, 1), sub(x, 1), mul(x, 2), div(x, 2), mod(x, 4), lt(x, 10), gt(x, 10)]
}
g fn (x: Cash): Any { add(x, 1.5) }
bad fn (x: Any): Bool { is-err(add(x, 1)) }
first(map(range(0, 3), (i) { [f(Meters(5)), g(Cash(2.5)), bad("s")] }))
"#;
        let value = same_in_every_jit_mode(source).expect("the program runs");
        let dec = |tenths: i64| Val::Dec(fastnum::D256::from(tenths) / fastnum::D256::from(10));
        let sums = Val::vec(vec![
            val!(6),
            val!(4),
            val!(10),
            dec(25),
            val!(1),
            val!(true),
            val!(false),
        ]);
        assert_eq!(value, Val::vec(vec![sums, dec(40), val!(true)]));
    }

    // A newtype over a numeric newtype reaches hot-std's `add` as the
    // interpreter's call does, whatever that call makes of it.
    #[test]
    fn compiled_arithmetic_takes_nested_newtypes_as_the_interpreter_does() {
        let source = r#"::t ns
Meters type Int
Box type Any
f fn (x: Any): Any { add(x, 1) }
first(map(range(0, 3), (i) { f(Box(Meters(5))) }))
"#;
        let _ = same_in_every_jit_mode(source);
    }

    // A fused pipeline stage that is a function ran its body on each element
    // as it was, where a call converts it by an implicit arrow at a parameter
    // of a declared type, or takes another overload that accepts it.
    #[test]
    fn a_fused_stage_function_takes_its_arguments_as_a_call_does() {
        let source = r#"::t ns
Meters type { v: Int }
Int -> Meters fn (n: Int): Meters { Meters({v: mul(n, 10)}) }
k fn (m: Meters): Bool { eq(m, 3) }
sq fn (x: Meters): Int { 1 }
sq fn (...xs: Int): Int { 7 }
arrows fn (n: Int): Int {
    range(1, n) |> filter(k) |> map((x) { 1 }) |> reduce((a, y) { add(a, y) }, 0)
}
overload fn (xs: Vec<Int>): Int { xs |> map(sq) |> reduce((a, y) { add(a, y) }, 0) }
first(map(range(0, 3), (i) { [arrows(5), overload([1, 2, 3])] }))
"#;
        assert_eq!(same_in_every_jit_mode(source), Ok(val!([0, 21])));
    }

    // A fused pipeline stage read by a bare name is what the interpreter's
    // lookup finds: not a function another body defines under the name,
    // and, in a function defined in a body, what its definer binds.
    #[test]
    fn a_fused_stage_reads_a_bare_name_as_the_interpreter_does() {
        let source = r#"::t ns
sq (x) { add(x, 100) }
defines fn (xs: Vec<Int>): Int {
    sq fn (x: Int): Int { mul(x, x) }
    xs |> map(sq) |> reduce((a, y) { add(a, y) }, 0)
}
reads fn (xs: Vec<Int>): Int { xs |> map(sq) |> reduce((a, y) { add(a, y) }, 0) }
tw fn (x: Int): Int { mul(x, x) }
outer fn (xs: Vec<Int>, tw: Any): Int {
    inner fn (ys: Vec<Int>): Int { ys |> map(tw) |> reduce((a, y) { add(a, y) }, 0) }
    inner(xs)
}
first(map(range(0, 3), (i) {
    [defines([1, 2, 3]), reads([1, 2, 3]), outer([1, 2, 3], (x) { add(x, 100) })]
}))
"#;
        assert_eq!(same_in_every_jit_mode(source), Ok(val!([14, 306, 306])));
    }

    // A self call prepares its arguments left to right, every one before any
    // arrow runs, as the interpreter's call does: compiled code halted on an
    // argument for a raw parameter before an earlier one, and ran an
    // argument's arrow before a later argument's Err halted.
    #[test]
    fn compiled_self_calls_halt_on_the_first_err_before_any_arrow() {
        let raw_after_owned = r#"::t ns
e1 fn (n: Int): Any { if(gt(n, 2), err("first"), "s") }
e2 fn (n: Int): Any { if(gt(n, 2), err("second"), add(n, 1)) }
lp fn (a: Any, n: Int): Any { if(gt(n, 5), a, lp(e1(n), e2(n))) }
lp("x", 0)
"#;
        let err = same_in_every_jit_mode(raw_after_owned).expect_err("the first Err halts");
        assert!(err.contains("first"), "{err}");
        let arrow_before_err = r#"::t ns
Meters type { v: Int }
Str -> Meters fn (s: Str): Meters {
    if(eq(s, "3"), fail("the arrow ran"), Meters({v: length(s)}))
}
e2 fn (n: Int): Any { if(gt(n, 2), err("second"), "t") }
lp fn (m: Meters, b: Any, n: Int): Any {
    if(gt(n, 5), [m, b], lp(Str(n), e2(n), add(n, 1)))
}
nt fn (m: Meters, b: Any, n: Int): Any {
    if(gt(n, 5), [m, b], first([nt(Str(n), e2(n), add(n, 1))]))
}
"#;
        for call in ["lp", "nt"] {
            let source = format!("{arrow_before_err}{call}(Meters({{v: 0}}), \"y\", 0)\n");
            let err = same_in_every_jit_mode(&source).expect_err("the Err halts");
            assert!(err.contains("second") && !err.contains("arrow ran"), "{call}: {err}");
        }
    }

    /// Helper to compile and execute Hot code with hot-std included and an
    /// explicit conf (e.g. to toggle the `jit.hof.fusion` kill switch).
    pub(super) fn compile_and_run_with_std_conf(
        source: &str,
        conf: Option<Val>,
    ) -> Result<Val, String> {
        run_with_std(source, conf, false, false)
    }

    /// Like [`compile_and_run_with_std_conf`], but the VM also holds the
    /// program's AST, as it does when the CLI runs a project.
    fn compile_and_run_with_std_ast(source: &str) -> Result<Val, String> {
        run_with_std(source, None, false, true)
    }

    /// Like [`compile_and_run_with_std_conf`], with the project pipeline's
    /// namespace-import pass (`resolve_all_variable_references`), which
    /// rewrites namespace-scope references to imports.
    fn compile_and_run_project_with_std_conf(
        source: &str,
        conf: Option<Val>,
    ) -> Result<Val, String> {
        run_with_std(source, conf, true, false)
    }

    fn run_with_std(
        source: &str,
        conf: Option<Val>,
        resolve_imports: bool,
        with_ast: bool,
    ) -> Result<Val, String> {
        run_with_std_edited(source, conf, resolve_imports, with_ast, |_| {})
    }

    /// Like [`run_with_std`], with `edit` applied to the compiled program.
    pub(super) fn run_with_std_edited(
        source: &str,
        conf: Option<Val>,
        resolve_imports: bool,
        with_ast: bool,
        edit: impl FnOnce(&mut crate::lang::bytecode::BytecodeProgram),
    ) -> Result<Val, String> {
        let (compiler, hot_ast) = compile_with_std(source, resolve_imports, with_ast)?;
        let mut program = compiler.get_program_arc();
        edit(Arc::make_mut(&mut program));
        let mut vm = VirtualMachine::new(
            program,
            hot_ast,
            compiler.get_function_mapping_arc(),
            compiler.get_core_functions_arc(),
            compiler.get_type_implementations_arc(),
            compiler.get_core_variables_arc(),
            conf,
        );

        vm.execute().map_err(|e| format!("{:?}", e))
    }

    /// `source` compiled with hot-std, and its AST when asked for.
    fn compile_with_std(
        source: &str,
        resolve_imports: bool,
        with_ast: bool,
    ) -> Result<(Compiler, Option<Arc<crate::lang::ast::HotAst>>), String> {
        use crate::lang::ast::Program;
        use std::path::Path;

        let mut compiler = Compiler::new();
        let test_program = parser::parse_hot(source).map_err(|e| format!("Parse error: {}", e))?;

        // Load hot-std
        let mut combined_program = Program {
            namespaces: Default::default(),
            current_namespace: test_program.current_namespace.clone(),
        };

        // Try to load hot-std from various possible locations
        let hot_std_paths = [
            "hot/pkg/hot-std/src",
            "../hot/pkg/hot-std/src",
            "../../hot/pkg/hot-std/src",
            "./hot/pkg/hot-std/src",
        ];

        for hot_std_path in &hot_std_paths {
            if Path::new(hot_std_path).exists()
                && let Ok(hot_std_program) = load_hot_std_from_path(hot_std_path) {
                    // Add hot-std namespaces
                    for (ns_path, namespace) in hot_std_program.namespaces {
                        combined_program.namespaces.insert(ns_path, namespace);
                    }
                    break;
                }
        }

        // Add test program namespaces
        for (ns_path, namespace) in test_program.namespaces {
            combined_program.namespaces.insert(ns_path, namespace);
        }
        if resolve_imports {
            crate::lang::compiler::resolver::resolve_all_variable_references(
                &mut combined_program,
            );
        }

        compiler
            .compile_program(&mut combined_program)
            .map_err(|e| format!("Compile error: {:?}", e))?;

        let hot_ast = with_ast
            .then(|| Arc::new(crate::lang::ast::HotAst::from_program(combined_program)));
        Ok((compiler, hot_ast))
    }

    /// Runs of one compiled program, each in a VM of its own, as a worker
    /// runs a build: `(result, functions and lambdas run on another VM's
    /// compiled code)` for each conf.
    fn runs_of_one_program(source: &str, confs: &[Val]) -> Vec<(Val, usize)> {
        let (compiler, _) = compile_with_std(source, false, false).expect("compiles");
        let program = compiler.get_program_arc();
        let function_mapping = compiler.get_function_mapping_arc();
        let core_functions = compiler.get_core_functions_arc();
        let type_implementations = compiler.get_type_implementations_arc();
        let core_variables = compiler.get_core_variables_arc();
        confs
            .iter()
            .map(|conf| {
                let mut vm = VirtualMachine::new(
                    Arc::clone(&program),
                    None,
                    Arc::clone(&function_mapping),
                    Arc::clone(&core_functions),
                    Arc::clone(&type_implementations),
                    Arc::clone(&core_variables),
                    Some(conf.clone()),
                );
                let result = vm.execute().expect("runs");
                (result, vm.jit_state_mut().shared_taken())
            })
            .collect()
    }

    const SHARED_CODE_PROGRAM: &str = r#"::t ns
square fn (x: Int): Int { mul(x, x) }
sum-squares fn (n: Int): Int { reduce(range(n), (acc, x) { add(acc, square(x)) }, 0) }
label fn (n: Int): Str { if(gt(n, 100), "big", "small") }
[sum-squares(50), sum-squares(60), label(sum-squares(3)), label(sum-squares(70))]"#;

    /// Each VM compiled for itself, so every run of a build warmed up and
    /// compiled the same functions again.
    #[test]
    fn vms_of_one_program_share_compiled_code() {
        let eager = val!({"jit": {"threshold": 1}});
        // A threshold this run never reaches: whatever it runs compiled, it
        // took from the first run.
        let cold = val!({"jit": {"threshold": 1000000}});
        let alone = val!({"jit": {"threshold": 1000000, "share": false}});
        let interpreted = val!({"jit": {"mode": "disabled"}});
        let runs = runs_of_one_program(
            SHARED_CODE_PROGRAM,
            &[eager.clone(), cold, alone, interpreted, eager],
        );
        let expected = val!([40425, 70210, "small", "big"]);
        for (index, (result, _)) in runs.iter().enumerate() {
            assert_eq!(*result, expected, "run {index}");
        }
        let taken: Vec<usize> = runs.iter().map(|(_, taken)| *taken).collect();
        assert_eq!(taken[0], 0, "the first run has nothing to take");
        assert!(taken[1] >= 3, "the second run takes the first's code: {taken:?}");
        assert_eq!(taken[2], 0, "`jit.share: false` compiles for itself");
        assert_eq!(taken[3], 0, "the interpreter takes none");
        assert!(taken[4] >= 3, "{taken:?}");
    }

    /// The VMs that run branches take the program's compiled code, what was
    /// there when they started and what comes after.
    #[test]
    fn branch_vms_take_shared_compiled_code() {
        let source = r#"::t ns
square fn (x: Int): Int { mul(x, x) }
cube fn (x: Int): Int { mul(x, square(x)) }
warm fn (n: Int): Int { reduce(range(n), (acc, x) { add(acc, cube(x)) }, 0) }
flow fn (n: Int): Int {
    r parallel {
        a cube(n)
        b square(n)
    }
    add(r.a, r.b)
}
[warm(20), map(range(30), flow), pmap(range(12), cube)]"#;
        let eager = val!({"jit": {"threshold": 1}});
        let interpreted = val!({"jit": {"mode": "disabled"}});
        let runs = runs_of_one_program(source, &[eager.clone(), eager, interpreted]);
        assert_eq!(runs[0].0, runs[2].0);
        assert_eq!(runs[1].0, runs[2].0);
        assert!(runs[1].1 >= 2, "{}", runs[1].1);
    }

    /// Compiled code calls a core function by the interpreter's direct path
    /// (it ran hot-std's function, which calls the native by name). The
    /// answers are the interpreter's: for the types the path takes, for
    /// those it leaves to hot-std's parameter check, for a Result argument,
    /// and where the namespace has a function of the same name.
    #[test]
    fn compiled_calls_of_core_functions_answer_as_the_interpreter_does() {
        let src = r#"::t ns
first fn (xs: Vec): Str { "the namespace's first" }
score fn (m: Map): Int { add(mul(get(m, "a"), 3), length(get(m, "tags"))) }
pick fn (x: Any, k: Any): Any { get(x, k) }
join fn (a: Any, b: Any): Any { concat(a, b) }
head fn (xs: Vec): Str { first(xs) }
safe fn (x: Any, k: Any): Str {
    r pick(x, k)
    if(is-err(r), "err", Str(r))
}
unwrapped fn (m: Map): Any { get(ok(m), "a") }
rows map(range(4), (i) { {a: i, tags: [i, i]} })
[
    map(rows, (m) { score(m) }),
    pick([10, 20], 1), pick({k: "v"}, "k"), pick("héllo", 1), pick({k: 1}, "missing"),
    join("a", "b"), join([1], [2]), safe(5, 0), safe(null, "k"),
    head([1, 2]), unwrapped({a: 7}),
]"#;
        let expected = val!([
            [2, 5, 8, 11],
            20, "v", "é", null,
            "ab", [1, 2], "err", "err",
            "the namespace's first", 7
        ]);
        for conf in [
            val!({"jit": {"mode": "disabled"}}),
            val!({"jit": {"threshold": 1}}),
        ] {
            let out = compile_and_run_with_std_conf(src, Some(conf.clone())).expect("run");
            assert_eq!(out, expected, "{conf:?}");
        }
    }

    /// The same program in VMs on several threads at once: they publish to
    /// and take from one table, and run the same code.
    #[test]
    fn vms_on_several_threads_share_compiled_code() {
        let (compiler, _) = compile_with_std(SHARED_CODE_PROGRAM, false, false).expect("compiles");
        let program = compiler.get_program_arc();
        let function_mapping = compiler.get_function_mapping_arc();
        let core_functions = compiler.get_core_functions_arc();
        let type_implementations = compiler.get_type_implementations_arc();
        let core_variables = compiler.get_core_variables_arc();
        let expected = val!([40425, 70210, "small", "big"]);
        std::thread::scope(|scope| {
            for thread in 0..8 {
                let program = &program;
                let function_mapping = &function_mapping;
                let core_functions = &core_functions;
                let type_implementations = &type_implementations;
                let core_variables = &core_variables;
                let expected = &expected;
                scope.spawn(move || {
                    for run in 0..20 {
                        let threshold = if (thread + run) % 3 == 0 { 1 } else { 2 };
                        let mut vm = VirtualMachine::new(
                            Arc::clone(program),
                            None,
                            Arc::clone(function_mapping),
                            Arc::clone(core_functions),
                            Arc::clone(type_implementations),
                            Arc::clone(core_variables),
                            Some(val!({"jit": {"threshold": threshold}})),
                        );
                        assert_eq!(vm.execute().expect("runs"), *expected);
                    }
                });
            }
        });
    }

    /// What sharing saves a worker: many short runs of one build. Prints
    /// the time of each way; run with `--ignored --nocapture`.
    #[test]
    #[ignore = "a measurement, not a check"]
    fn time_runs_of_one_program_with_and_without_shared_code() {
        let source = r#"::t ns
square fn (x: Int): Int { mul(x, x) }
sum-squares fn (n: Int): Int { reduce(range(n), (acc, x) { add(acc, square(x)) }, 0) }
score fn (m: Map): Int { add(mul(get(m, "a"), 3), length(get(m, "tags"))) }
rank fn (items: Vec): Vec { items |> map((m) { score(m) }) |> filter((s) { gt(s, 10) }) }
handle fn (n: Int): Int {
    items map(range(n), (i) { {a: i, tags: [i, i]} })
    add(sum-squares(n), length(rank(items)))
}
handle(400)"#;
        for (size, source) in [
            ("nothing", "::t ns\n1".to_string()),
            ("small", source.to_string()),
            ("large", source.replace("handle(400)", "handle(6000)")),
        ] {
            let source = source.as_str();
            println!("-- {size}");
            for (name, conf) in [
                ("interpreter", val!({"jit": {"mode": "disabled"}})),
                ("jit, each VM alone", val!({"jit": {"share": false}})),
                ("jit, shared", val!({})),
            ] {
                let confs = vec![conf; 300];
                let before = crate::lang::runtime::jit::global_jit_stats();
                let start = std::time::Instant::now();
                let runs = runs_of_one_program(source, &confs);
                let elapsed = start.elapsed();
                let after = crate::lang::runtime::jit::global_jit_stats();
                let taken: usize = runs.iter().map(|(_, taken)| *taken).sum();
                println!(
                    "{name:<20} {:>8.2} ms per run ({} runs, {taken} taken, {} compiled, {} bailed out)",
                    elapsed.as_secs_f64() * 1000.0 / runs.len() as f64,
                    runs.len(),
                    after.compilations - before.compilations,
                    after.bailouts - before.bailouts,
                );
            }
    }
    }

    /// An Int op's overflow, a zero divisor, and a call of a value that isn't
    /// a function give the same values in compiled code as in the
    /// interpreter: checked, dropped, returned, kept in a collection.
    #[test]
    fn numeric_errs_match_in_interpreter_and_compiled_code() {
        let src = r#"::t ns
big 9223372036854775807
smallest sub(sub(0, big), 1)
add-ints fn (a: Int, b: Int) { add(a, b) }
mul-ints fn (a: Int, b: Int) { mul(a, b) }
pow-ints fn (a: Int, b: Int) { pow(a, b) }
mod-ints fn (a: Int, b: Int) { mod(a, b) }
div-decs fn (a: Dec, b: Dec) { div(a, b) }
checked fn (a: Int, b: Int) { r add(a, b)  if(is-err(r), "caught", r) }
dropped fn (a: Int, b: Int) { r mod(a, b)  "dropped" }
kept fn (a: Int, b: Int) { [mul(a, b), 1] }
call-value fn (v) { v(1) }
show fn (r: Result) { if(is-err(r), `Err ${err-message(r)}`, r) }
[
    show(add-ints(1, 2)), show(add-ints(big, 1)), show(mul-ints(big, 2)),
    show(pow-ints(10, 18)), show(pow-ints(10, 19)), show(pow-ints(3, 39)),
    show(mod-ints(5, 0)), show(mod-ints(smallest, -1)), show(div-decs(1.5, 0.0)),
    show(checked(big, 1)), show(checked(1, 1)), show(dropped(5, 0)),
    show(first(kept(big, 2))), show(abs(smallest)), show(floor(1000000000000000000000.5)),
    show(Int(10000000000000000000.5)), show(call-value(5)),
]"#;
        let overflow = "Err Integer overflow";
        let expected = val!([
            3, overflow, overflow,
            1000000000000000000_i64, overflow, 4052555153018976267_i64,
            "Err Modulo by zero", 0, "Err Division by zero",
            "caught", 2, "dropped",
            overflow, overflow, overflow,
            overflow, "Err Cannot call a value of type Int"
        ]);
        for conf in [
            val!({"jit": {"mode": "disabled"}}),
            val!({"jit": {"threshold": 1}}),
        ] {
            let out = compile_and_run_with_std_conf(src, Some(conf.clone())).expect("run");
            assert_eq!(out, expected, "{conf:?}");
        }
    }

    /// A compiled self tail call loops, without leaking what each call made,
    /// whatever its arguments: numeric ops whose Errs halt at the op or are
    /// kept as values, a call in between, owned temporaries and locals made
    /// before or inside the flow.
    #[test]
    fn compiled_tail_calls_loop_whatever_their_arguments() {
        let src = r#"::t ns
sum-three fn (i: Int, acc: Int): Int {
    if(lte(i, 0), acc, sum-three(sub(i, 1), add(add(acc, i), 1)))
}
mixed fn (i: Int, acc: Int, m: Int): Int {
    if(lte(i, 0), acc, mixed(sub(i, 1), add(mod(acc, m), i), m))
}
score fn (i: Int): Int { mul(mod(i, 7), 3) }
with-call fn (i: Int, acc: Int): Int {
    if(lte(i, 0), acc, with-call(sub(i, 1), add(acc, score(i))))
}
pre-local fn (i: Int, acc: Int): Int {
    s `x${i}`
    if(lte(i, 0), acc, pre-local(sub(i, 1), add(acc, length(s))))
}
nested fn (i: Int, acc: Int): Int {
    cond {
        lte(i, 0) => acc
        => {
            t `z${i}`
            cond {
                eq(mod(i, 2), 0) => nested(sub(i, 1), add(acc, length(t)))
                => nested(sub(i, 1), add(mod(acc, 1000003), 1))
            }
        }
    }
}
str-acc fn (i: Int, acc: Str): Str {
    if(lte(i, 0), acc, str-acc(sub(i, 1), if(eq(mod(i, 2), 0), acc, `${acc}`)))
}
[
    sum-three(100000, 0), mixed(100000, 0, 7), with-call(100000, 0),
    pre-local(100000, 0), nested(100000, 0), str-acc(100000, "s"),
]"#;
        let expected = val!([5000150000_i64, 1, 900000, 588895, 344450, "s"]);
        for conf in [
            val!({"jit": {"mode": "disabled"}}),
            val!({"jit": {"threshold": 1}}),
        ] {
            let out = compile_and_run_with_std_conf(src, Some(conf.clone())).expect("run");
            assert_eq!(out, expected, "{conf:?}");
        }
    }

    /// A capture a local function couldn't resolve when it was created (a
    /// binding made after it) comes from the call that created it, while
    /// that call runs, and never from the frames of a later caller.
    #[test]
    fn unresolved_capture_comes_from_the_definer_only() {
        let in_definer = r#"::t ns
make fn () {
    h fn () { `${later} via h` }
    later "definer later"
    h()
}
caller fn () {
    later "caller later"
    make()
}
caller()"#;
        let escaped = r#"::t ns
make fn () {
    h fn () { `${later} via h` }
    later "definer later"
    h
}
caller fn () {
    later "caller later"
    f make()
    f()
}
caller()"#;
        for conf in [
            val!({"jit": {"mode": "disabled"}}),
            val!({"jit": {"threshold": 1}}),
        ] {
            let out = compile_and_run_with_std_conf(in_definer, Some(conf.clone())).expect("run");
            assert_eq!(out, Val::from("definer later via h"), "{conf:?}");
            let err = compile_and_run_with_std_conf(escaped, Some(conf.clone()))
                .expect_err("the definer's binding is gone");
            assert!(err.contains("Variable 'later' not found"), "{conf:?}: {err}");
        }
    }

    /// Overload dispatch chooses on the arguments as passed, then prepares
    /// them for the overload it calls: a sibling that declares a `Result`
    /// receives an Err, and an Ok is matched by its value. A sibling whose
    /// parameter is eager never receives a thunk built for a lazy one.
    #[test]
    fn overload_dispatch_prepares_args_for_the_overload_called() {
        let src = r#"::t ns
f fn
(x: Result): Str { if(is-err(x), "result-err", "result-ok") },
(x: Str): Str { "str" }
h fn
(x: Fn): Str { "fn" },
(lazy x: Int): Str { `lazy ${do x}` }
probe fn (): Str {
    r err("boom")
    o ok("hi")
    s "hi"
    `${f(r)} ${f(o)} ${f(s)} ${h(add(1, 2))}`
}
probe()"#;
        for conf in [
            val!({"jit": {"mode": "disabled"}}),
            val!({"jit": {"threshold": 1}}),
        ] {
            let out = compile_and_run_with_std_conf(src, Some(conf.clone())).expect("run");
            assert_eq!(out, Val::from("result-err str str lazy 3"), "{conf:?}");
        }
    }

    /// A consumed overflow halts with the same message either way.
    #[test]
    fn consumed_overflow_halts_in_interpreter_and_compiled_code() {
        let src = r#"::t ns
grow fn (a: Int) { mul(add(a, 1), 2) }
grow(9223372036854775807)"#;
        for conf in [
            val!({"jit": {"mode": "disabled"}}),
            val!({"jit": {"threshold": 1}}),
        ] {
            let err = compile_and_run_with_std_conf(src, Some(conf.clone()))
                .expect_err("the overflow halts");
            assert!(err.contains("Result error: Integer overflow"), "{conf:?}: {err}");
        }
    }

    fn load_hot_std_from_path(
        hot_std_path: &str,
    ) -> Result<crate::lang::ast::Program, Box<dyn std::error::Error>> {
        use crate::lang::ast::Program;
        use std::fs;
        use std::path::Path;

        let mut program = Program {
            namespaces: Default::default(),
            current_namespace: crate::lang::ast::NsPath::new(),
        };

        // Recursively find all .hot files in hot-std (excluding test directories)
        fn find_hot_files(dir: &Path, files: &mut Vec<std::path::PathBuf>) -> std::io::Result<()> {
            for entry in fs::read_dir(dir)? {
                let entry = entry?;
                let path = entry.path();
                let path_str = path.to_string_lossy();

                // Skip test directories and test.hot file
                if path_str.contains("/test/") || path_str.ends_with("/test") || path_str.ends_with("/test.hot") {
                    continue;
                }

                if path.is_dir() {
                    find_hot_files(&path, files)?;
                } else if path.extension().and_then(|s| s.to_str()) == Some("hot") {
                    files.push(path);
                }
            }
            Ok(())
        }

        let mut hot_files = Vec::new();
        find_hot_files(Path::new(hot_std_path), &mut hot_files)?;

        // Parse each hot-std file
        for file_path in hot_files {
            if let Ok(content) = fs::read_to_string(&file_path)
                && let Ok(file_program) = parser::parse_hot(&content) {
                    for (ns_path, namespace) in file_program.namespaces {
                        program.namespaces.insert(ns_path, namespace);
                    }
                }
        }

        Ok(program)
    }

    #[test]
    fn test_fail_single_arity_with_string() {
        let source = r#"
            ::test ns

            test_fail fn () {
                ::hot::exec/fail("Something went wrong")
            }

            result test_fail()
        "#;

        let result = compile_and_run(source);
        assert!(result.is_err(), "fail() should return an error");
        assert!(result.unwrap_err().contains("Something went wrong"));
    }

    #[test]
    fn test_fail_single_arity_with_map() {
        let source = r#"
            ::test ns

            test_fail fn () {
                ::hot::exec/fail({"code": 404, "message": "Not found"})
            }

            result test_fail()
        "#;

        let result = compile_and_run(source);
        assert!(result.is_err(), "fail() should return an error");
    }

    #[test]
    fn test_fail_two_arity() {
        let source = r#"
            ::test ns

            test_fail fn () {
                ::hot::exec/fail("Database error", {"table": "users", "op": "insert"})
            }

            result test_fail()
        "#;

        let result = compile_and_run(source);
        assert!(result.is_err(), "fail() should return an error");
        assert!(result.unwrap_err().contains("Database error"));
    }

    #[test]
    fn test_vm_failure_state() {
        // Test that VM failure state is properly set
        let vm = create_test_vm();

        // Initially not failed
        assert!(!vm.has_failed());
        assert!(vm.get_failure().is_none());

        // Set failure
        let msg = "Test failure".to_string();
        let data = val!({"error": "test"});
        let is_first = vm.set_failure(msg.clone(), data.clone());

        assert!(is_first, "First failure should return true");
        assert!(vm.has_failed());

        let failure = vm.get_failure().expect("Should have failure");
        assert_eq!(failure.msg, msg);

        // Try to set another failure (should not override)
        let is_first_again = vm.set_failure("Second failure".to_string(), Val::Null);
        assert!(!is_first_again, "Second failure should return false");

        // Original failure should still be there
        let failure = vm.get_failure().expect("Should still have original failure");
        assert_eq!(failure.msg, msg);
    }

    #[test]
    fn test_failure_constructs_proper_type() {
        let source = r#"
            ::test ns

            test_fail fn () {
                ::hot::exec/fail("Error message", {"code": 500})
            }

            result test_fail()
        "#;

        // This test verifies that fail constructs a Failure type {msg, err}
        // The actual execution will fail, but we're testing the structure
        let result = compile_and_run(source);
        assert!(result.is_err());
    }

    #[test]
    fn test_fail_in_conditional() {
        let source = r#"
            ::test ns

            process fn (x: Int): Int {
                cond {
                    ::hot::cmp/lt(x, 0) => { ::hot::exec/fail("Negative number not allowed", x) }
                    => { ::hot::math/mul(x, 2) }
                }
            }

            result process(-5)
        "#;

        let result = compile_and_run(source);
        assert!(result.is_err(), "Should fail on negative input");
        assert!(result.unwrap_err().contains("Negative number"));
    }

    #[test]
    fn test_fail_in_flow() {
        let source = r#"
            ::test ns

            validate fn (x: Int): Int {
                serial {
                    check_positive ::hot::bool/if(
                        ::hot::cmp/gt(x, 0),
                        x,
                        ::hot::exec/fail("Must be positive", x)
                    )
                    doubled ::hot::math/mul(check_positive, 2)
                    doubled
                }
            }

            result validate(-10)
        "#;

        let result = compile_and_run(source);
        assert!(result.is_err(), "Should fail in flow");
    }

    #[test]
    fn test_failure_state_reset() {
        let mut vm = create_test_vm();

        // Set failure
        vm.set_failure("Test error".to_string(), Val::Null);
        assert!(vm.has_failed());

        // Reset state
        vm.reset_state();
        assert!(!vm.has_failed(), "Failure state should be reset");
        assert!(vm.get_failure().is_none());
    }

    #[test]
    fn test_fail_in_pmap_propagates() {
        // pmap shares `map`'s halt-propagation contract: an unhandled
        // `fail()` inside the callback propagates out of pmap. Workers
        // complete their in-flight chunks (no wasted parallel work),
        // then pmap surfaces the lowest-input-index halt — same
        // observable result as a sequential `map`.

        let source = r#"
            ::test ns

            process fn (x: Int): Int {
                ::hot::bool/if(
                    ::hot::cmp/eq(x, 5),
                    ::hot::exec/fail("Found 5", x),
                    ::hot::math/mul(x, 2)
                )
            }

            numbers [1, 2, 3, 4, 5, 6, 7, 8, 9, 10]
            pmap-result ::hot::coll/pmap(numbers, process)
        "#;

        let result = compile_and_run_with_std(source);
        assert!(
            result.is_err(),
            "pmap should propagate the unhandled fail(): {:?}",
            result
        );
        let msg = format!("{:?}", result.unwrap_err());
        assert!(
            msg.contains("Found 5"),
            "pmap propagated error should carry the original failure message, got: {msg}"
        );
    }

    #[test]
    fn test_err_in_pmap_recovers_via_if_err() {
        // The idiomatic way to keep going past a failing per-item call
        // is `if-err` inside the callback. The callback returns a
        // domain-typed fallback and pmap completes normally. (`if-err`
        // handles an Err value; a `fail()` would halt.)

        let source = r#"
            ::test ns

            process fn (x: Int): Int {
                ::hot::type/if-err(
                    ::hot::bool/if(
                        ::hot::cmp/eq(x, 5),
                        ::hot::type/err("Found 5"),
                        ::hot::math/mul(x, 2)
                    ),
                    (e: Any) { -1 }
                )
            }

            numbers [1, 2, 3, 4, 5, 6, 7, 8, 9, 10]
            pmap-result ::hot::coll/pmap(numbers, process)
        "#;

        let result = compile_and_run_with_std(source);
        assert!(result.is_ok(), "pmap with if-err should succeed: {:?}", result);

        if let Val::Vec(vec) = result.unwrap() {
            assert_eq!(vec.len(), 10, "all 10 items present");
            // index 4 is x=5 which recovered to -1
            assert_eq!(vec[4], Val::Int(-1), "recovered slot should be -1");
            assert_eq!(vec[0], Val::Int(2), "first item computed normally");
        } else {
            panic!("Expected Vec");
        }
    }

    #[test]
    fn pmap_callback_runtime_errors_have_interpreter_jit_parity() {
        let source = r#"::test ns
process fn (x: Int): Vec {
    values [1, 2]
    index sub(0, 1)
    values[index] x
    values
}
pmap([1, 2, 3, 4, 5, 6, 7, 8], process)"#;

        // A runtime error in a callback halts pmap, in both modes.
        for conf in [
            crate::val!({"engine": {"threads": 2}, "jit": {"mode": "off"}}),
            crate::val!({"engine": {"threads": 2}, "jit": {"threshold": 1}}),
        ] {
            let out = compile_and_run_with_std_conf(source, Some(conf.clone()));
            assert!(
                out.as_ref()
                    .is_err_and(|e| e.contains("Vector index cannot be negative")),
                "with {conf:?}: expected the callback's halt, got {out:?}"
            );
        }
    }

    /// Helper to create a test VM
    fn create_test_vm() -> VirtualMachine {
        use crate::lang::bytecode::BytecodeProgram;
        use crate::lang::compiler::core_registry::CoreVariableRegistry;

        let program = Arc::new(BytecodeProgram::new());
        let function_mapping = Arc::new(indexmap::IndexMap::new());
        let core_functions = Arc::new(indexmap::IndexMap::new());
        let type_implementations = Arc::new(indexmap::IndexMap::new());
        let core_variables = Arc::new(CoreVariableRegistry::new());

        VirtualMachine::new(
            program,
            None,
            function_mapping,
            core_functions,
            type_implementations,
            core_variables,
            None,
        )
    }

    /// A type's constructor called with more arguments than any of its
    /// definitions takes is an error, rather than dropping the extra ones.
    #[test]
    fn constructors_reject_extra_arguments() {
        let types = "::t ns\nRec type { x: Int }\nfn (a: Int, b: Int): Rec { Rec({x: add(a, b)}) }\nMeters type Int\nE enum { V(Int), U }\n";
        for call in ["call(Rec, [1, 2, 3])", "call(Meters, [1, 2])", "call(E.V, [1, 2])"] {
            let message = match compile_and_run_with_std(&format!("{types}{call}")) {
                Err(err) => err,
                Ok(value) if value.is_err() => format!("{value:?}"),
                Ok(value) => panic!("{call} gave {value:?}"),
            };
            assert!(message.contains("arguments, got"), "{call}: {message}");
        }
        let ok = compile_and_run_with_std(&format!("{types}call(Rec, [1, 2]).x")).expect("two arguments");
        assert_eq!(ok, Val::Int(3));
    }

    /// A source run interpreted, compiled at the first call, and with the
    /// JIT off, which must all give `expected`.
    fn assert_same_in_every_engine(src: &str, expected: &Val) {
        for conf in [
            None,
            Some(crate::val!({"jit": {"threshold": 1}})),
            Some(crate::val!({"jit": {"mode": "off"}})),
        ] {
            let out = compile_and_run_with_std_conf(src, conf.clone())
                .unwrap_or_else(|e| panic!("{conf:?} run failed: {e}\n{src}"));
            assert_eq!(&out, expected, "{conf:?} result for:\n{src}");
        }
    }

    /// Data that holds a `$type` key, as parsed JSON may, is a plain Map:
    /// it passes `Map`, is checked as one in a field without looping on
    /// itself, and passes no scalar or Vec parameter by its `$val`.
    #[test]
    fn json_with_a_type_key_is_a_plain_map() {
        let source = r#"::t ns
R type { m: Map<Str, Any> }
takes-map fn (m: Map): Str { "map" }
takes-int fn (x: Int): Str { "int" }
takes-vec fn (x: Vec): Str { "vec" }
as-any fn (x: Any): Any { x }
all fn (): Vec {
    a ::hot::json/from-json(`{"$type": "user", "$val": {"a": 1}}`)
    b ::hot::json/from-json(`{"$type": "::unseen/Foo", "$val": {"a": 1}, "extra": 2}`)
    c ::hot::json/from-json(`{"$type": "customer", "name": "Alice"}`)
    d ::hot::json/from-json(`{"$type": "foo", "$val": 5, "extra": 1}`)
    e ::hot::json/from-json(`{"$type": "foo", "$val": [1], "extra": 1}`)
    [eq(R({m: a}).m, a), eq(R({m: b}).m, b),
     takes-map(as-any(c)), is-map(c), is-type(c, Map),
     match c { Map => { "m" } _ => { "other" } },
     is-err(takes-int(as-any(d))), is-err(takes-vec(as-any(e))),
     length(c), get(c, "name")]
}
all()
all()"#;
        assert_same_in_every_engine(
            source,
            &val!([true, true, "map", true, true, "m", true, true, 2, "Alice"]),
        );
    }

    /// `length`, `is-empty` and `get` read a value as their parameter
    /// check does, on every path: a type over a collection is what it
    /// holds, through any number of such types, and an enum variant or a
    /// type over a scalar is no collection.
    #[test]
    fn collection_reads_of_tagged_values_follow_the_parameter_check() {
        let source = r#"::t ns
Meters type Int
Tags type Vec
Name type Str
Box type Any
Rec type { a: Int, b: Int }
E enum { Unit, Text(Str), R(Rec) }
as-any fn (x: Any): Any { x }
all fn (): Vec {
    [length(as-any(Tags([1, 2, 3]))), length(as-any(Name("abcd"))),
     length(as-any(Rec({a: 1, b: 2}))), length(as-any(Box(Tags([1])))),
     length(as-any(Box({a: 1, b: 2, c: 3}))),
     get(as-any(Tags([1, 2, 3])), 1), get(as-any(Tags([1, 2, 3])), 1, "miss"),
     get(as-any(Rec({a: 1, b: 2})), "b"), get(as-any(Rec({a: 1, b: 2})), "c", 9),
     is-empty(as-any(Tags([]))), is-empty(as-any(Name("x"))),
     is-err(length(as-any(Meters(5)))), is-err(length(as-any(E.Unit))),
     is-err(length(as-any(E.Text("hello")))), is-err(length(as-any(Box(Meters(5))))),
     is-err(get(as-any(E.Unit), "$type")), is-err(get(as-any(Meters(5)), "$val")),
     is-err(get(as-any(Meters(5)), "$val", 0)), is-err(is-empty(as-any(Meters(0)))),
     is-err(is-empty(as-any(E.Unit)))]
}
all()
all()"#;
        assert_same_in_every_engine(
            source,
            &val!([
                3, 4, 2, 1, 3, 2, 2, 2, 9, true, false, true, true, true, true, true, true,
                true, true, true
            ]),
        );
    }

    /// A refinement's length bounds count what a refined newtype holds,
    /// not the keys of its tagged form.
    #[test]
    fn length_bounds_of_refined_newtypes_count_what_they_hold() {
        let source = r#"::t ns
Name type Str
ShortName type Name where lte(length(%), 5)
LongName type Name where gte(length(%), 3)
Tags type Vec
NonEmptyTags type Tags where gt(length(%), 0)
as-any fn (x: Any): Any { x }
all fn (): Vec {
    [is-err(ShortName(as-any(Name("abcdefghij")))), is-err(ShortName(as-any(Name("abc")))),
     is-err(LongName(as-any(Name("abcdef")))), is-err(LongName(as-any(Name("ab")))),
     is-err(NonEmptyTags(as-any(Tags([])))), is-err(NonEmptyTags(as-any(Tags([1]))))]
}
all()
all()"#;
        assert_same_in_every_engine(source, &val!([true, false, false, true, true, false]));
    }

    /// A constrained record or enum takes its own values, and record data
    /// at a parameter, not a value of another type; an alias of one is
    /// tested by its tag as the type it names is.
    #[test]
    fn constrained_records_and_enums_check_the_type_they_are_given() {
        let source = r#"::t ns
Meters type Int
Pos type Int where gt(%, 0)
Rec type { x: Pos }
Other type { x: Int }
RecAlias type Rec
CE enum { A(Int), B } where not(eq(%, CE.A(0)))
CEAlias type CE
E enum { U }
take-ce fn (e: CE): Str { "ce" }
take-rec fn (r: Rec): Str { "rec" }
as-any fn (x: Any): Any { x }
all fn (): Vec {
    [is-err(take-ce(as-any(42))), take-ce(as-any(CE.A(1))), take-ce(as-any(CE.B)),
     is-err(take-ce(as-any(E.U))),
     is-err(take-rec(as-any(E.U))), is-err(take-rec(as-any(Meters(5)))),
     is-err(take-rec(as-any(Other({x: 5})))), take-rec(as-any({x: 5})),
     is-err(take-rec(as-any({x: -5}))), take-rec(as-any(Rec({x: 5}))),
     is-type(as-any({x: 5}), Rec), is-type(as-any({x: 5}), RecAlias),
     is-type(as-any(Rec({x: 5})), RecAlias), is-type(as-any(Other({x: 5})), RecAlias),
     is-type(as-any(42), CEAlias), is-type(as-any(CE.B), CEAlias),
     match as-any({x: 5}) { RecAlias => { "yes" } _ => { "no" } }]
}
all()
all()"#;
        assert_same_in_every_engine(
            source,
            &val!([
                true, "ce", "ce", true, true, true, true, "rec", true, "rec", false, false, true,
                false, false, true, "no"
            ]),
        );
    }

    /// A type over `Any` is a Map only when what it holds is one, and is
    /// read through to what it holds, however deep, at a built-in type.
    #[test]
    fn types_over_any_are_read_through_every_layer() {
        let source = r#"::t ns
Meters type Int
Box type Any
Box2 type Box
Pos type Int where gt(%, 0)
E enum { U, V(Int) }
take-map fn (m: Map): Str { "map" }
take-int fn (x: Int): Int { x }
take-pos fn (x: Pos): Int { x }
as-any fn (x: Any): Any { x }
all fn (): Vec {
    [is-map(as-any(Box(E.U))), is-map(as-any(Box(Meters(5)))), is-map(as-any(Box({a: 1}))),
     is-type(as-any(Box(E.V(1))), Map), is-err(take-map(as-any(Box(E.U)))),
     take-map(as-any(Box({a: 1}))),
     take-int(as-any(Box(Meters(5)))), take-pos(as-any(Box(Meters(5)))),
     take-int(as-any(Box2(Box(5))))]
}
all()
all()"#;
        assert_same_in_every_engine(
            source,
            &val!([false, false, true, false, true, "map", 5, 5, 5]),
        );
    }

    /// A variant holding a record a var import names checks the fields an
    /// update writes, as one naming the record directly does.
    #[test]
    fn updates_of_variants_holding_var_imported_records_check_fields() {
        let source = r#"::lib ns
PRec type { y: Int }

::t ns
PRec ::lib/PRec
E enum { X(PRec), Y(::lib/PRec) }
H type { e: E }
all fn (): Vec {
    [is-err(assoc-in(H({e: E.X(PRec({y: 1}))}), ["e", "y"], "s")),
     is-err(assoc-in(H({e: E.Y(PRec({y: 1}))}), ["e", "y"], "s"))]
}
all()
all()"#;
        assert_same_in_every_engine(source, &val!([true, true]));
    }

    /// Deep updates, deep merges and walks check the plain fields of the
    /// typed values they wrote into, and keep what the checks converted.
    #[test]
    fn deep_updates_check_and_convert_the_fields_they_write() {
        let types = "::t ns
Meters type Int
Rec type { count: Int, dist: Int }
Inner type { n: Int }
Outer type { inner: Inner, tag: Str }
";
        let source = format!(
            "{types}{}",
            r#"all fn (): Vec {
    r Rec({count: 1, dist: 2})
    o Outer({inner: Inner({n: 1}), tag: "a"})
    [assoc-in(r, ["count"], 5.0), assoc-in(r, ["dist"], Meters(5)),
     assoc-in(o, ["inner", "n"], 2.0), is-err(assoc-in(o, ["inner", "n"], "bad")),
     is-err(merge(o, {inner: {n: "bad"}})), merge(o, {inner: {n: 3.0}}),
     is-err(postwalk-replace({"a": 1}, o)),
     update-in(o, ["inner", "n"], (n) { add(n, 0.0) })]
}
all()
all()"#
        );
        let expected = compile_and_run_with_std(&format!(
            "{types}{}",
            r#"[Rec({count: 5, dist: 2}), Rec({count: 1, dist: 5}),
 Outer({inner: Inner({n: 2}), tag: "a"}), true, true,
 Outer({inner: Inner({n: 3}), tag: "a"}), true,
 Outer({inner: Inner({n: 1}), tag: "a"})]"#
        ))
        .unwrap();
        assert_same_in_every_engine(&source, &expected);
    }
}

/// Regression tests for a VM bug where a 0-arg lambda defined inside a
/// fn body and immediately invoked causes runaway recursion that blows
/// the OS stack. Hoisting the same lambda to a top-level binding works.
///
/// See conversation circa 2026-04-20 (mcp::test::ai). Symptoms:
///
/// ```text
/// thread 'tokio-rt-worker' has overflowed its stack
/// fatal runtime error: stack overflow, aborting
/// ```
///
/// These tests run on the small default cargo-test stack so the bug
/// surfaces as either a depth-guard error or a panic — never as a
/// silent abort.
#[cfg(test)]
mod inline_zero_arg_lambda_tests {
    use super::run_tests::{compile_and_run, compile_and_run_with_std};

    #[test]
    fn inline_zero_arg_lambda_returning_int_can_be_called() {
        let source = r#"
            ::test ns

            main fn (): Int {
                f fn (): Int { 42 }
                f()
            }

            result main()
        "#;
        let result = compile_and_run(source);
        assert!(
            result.is_ok(),
            "0-arg lambda invocation should succeed, got: {:?}",
            result
        );
    }

    #[test]
    fn inline_zero_arg_lambda_returning_map_can_be_called() {
        let source = r#"
            ::test ns

            main fn (): Map {
                f fn (): Map { {url: "https://example.com"} }
                f()
            }

            result main()
        "#;
        let result = compile_and_run(source);
        assert!(
            result.is_ok(),
            "0-arg lambda returning map should succeed, got: {:?}",
            result
        );
    }

    /// Pass an inline 0-arg lambda to a callee that calls it. This is
    /// the exact pattern that broke `::mcp::ai/resolve-spec`.
    #[test]
    fn inline_zero_arg_lambda_passed_then_called() {
        let source = r#"
            ::test ns

            invoke fn (g: Fn): Map {
                g()
            }

            main fn (): Map {
                spec fn (): Map { {url: "https://example.com"} }
                invoke(spec)
            }

            result main()
        "#;
        let result = compile_and_run(source);
        assert!(
            result.is_ok(),
            "0-arg lambda passed-then-called should succeed, got: {:?}",
            result
        );
    }

    /// The exact resolve-spec shape: caller binds a 0-arg lambda, passes
    /// it through a namespace-aliased fn whose body uses `cond` +
    /// `is-fn(...)` + `is-map(...)` and string interpolation in the
    /// fail branch. This is what blew the stack in the mcp tests.
    #[test]
    fn cond_is_fn_dispatch_with_inline_lambda_resolves() {
        let source = r#"
            ::test::resolver ns

            resolve-spec fn (spec: Any): Bool {
                is-map(spec)
            }
        "#;
        let caller = r#"
            ::test ns

            main fn (): Bool {
                spec fn (): Map { {url: "https://example.com/mcp"} }
                ::test::resolver/resolve-spec(spec)
            }

            result main()
        "#;
        let combined = format!("{}\n{}", source, caller);
        let result = compile_and_run_with_std(&combined);
        assert!(
            result.is_ok(),
            "cond+is-fn dispatch on inline 0-arg lambda should succeed, got: {:?}",
            result
        );
    }

    #[test]
    fn top_level_zero_arg_fn_works_as_baseline() {
        let source = r#"
            ::test ns

            f fn (): Int { 42 }

            main fn (): Int {
                f()
            }

            result main()
        "#;
        let result = compile_and_run(source);
        assert!(
            result.is_ok(),
            "top-level 0-arg fn should succeed (baseline), got: {:?}",
            result
        );
    }
}

#[cfg(test)]
mod parallel_failure_tests {
    use crate::lang::runtime::vm::{FailureState, VmFailureState};

    #[test]
    fn test_multiple_failures_first_wins() {
        let failure = |msg: String| FailureState {
            msg,
            data: crate::val::Val::Null,
            plain_vm_error: false,
            consumed: false,
        };
        for _ in 0..200 {
            let state = VmFailureState::default();
            let first: Vec<String> = std::thread::scope(|scope| {
                let branches: Vec<_> = (0..4)
                    .map(|i| {
                        let (state, failure) = (&state, &failure);
                        scope.spawn(move || {
                            let won = state.set(failure(format!("branch {i}")));
                            // Whoever sees the failure finds its record.
                            assert!(state.is_set() && state.get().is_some());
                            won.then(|| format!("branch {i}"))
                        })
                    })
                    .collect();
                branches
                    .into_iter()
                    .filter_map(|branch| branch.join().unwrap())
                    .collect()
            });
            assert_eq!(first, [state.get().unwrap().msg]);
            state.reset();
            assert!(!state.is_set() && state.get().is_none());
        }
    }
}

