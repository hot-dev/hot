//! `hot check` and the program that runs agree: a call that works isn't
//! reported, and beside each rule that lets one through, the mistake next
//! to it still is. The Hot side of these is in
//! `hot/test/checker-agreement.hot`.

use crate::type_checking_errors::compile_files;
use hot::lang::errors::CompilerError;

fn check(source: &str) -> (Vec<CompilerError>, Vec<CompilerError>) {
    compile_files(&[("test.hot", &format!("::test ns\n{source}"))])
}

/// `source`, with each line of `calls` after it, has no errors.
#[track_caller]
fn fine(source: &str, calls: &[&str]) {
    let (errors, _) = check(&format!("{source}\n{}\n", calls.join("\n")));
    assert!(errors.is_empty(), "{source}\n{errors:#?}");
}

/// Each of `calls` after `source` has one error, of the code beside it.
#[track_caller]
fn refused(source: &str, calls: &[(&str, &str)]) {
    for (call, code) in calls {
        let (errors, _) = check(&format!("{source}\n{call}\n"));
        let codes: Vec<&str> = errors.iter().map(CompilerError::code).collect();
        assert_eq!(codes, vec![*code], "{call}\n{errors:#?}");
    }
}

fn warnings(source: &str, code: &str) -> Vec<String> {
    let (errors, warnings) = check(source);
    assert!(errors.is_empty(), "{source}\n{errors:#?}");
    warnings
        .iter()
        .filter(|w| w.code() == code)
        .map(ToString::to_string)
        .collect()
}

/// C3: a record is a Map of its fields.
#[test]
fn a_record_passes_as_a_map_that_takes_its_fields() {
    let types = "User type { id: Str, name: Str? }
any-map fn (m: Map<Str, Any>): Int { length(m) }
any-key fn (m: Map<Any, Any>): Int { length(m) }
or-str fn (m: Map<Str, Any> | Str): Int { 1 }
maybe fn (m: Map<Str, Any>?): Int { 1 }
many fn (m: Vec<Map<Str, Any>>): Int { 1 }
strs fn (m: Map<Str, Str>): Int { length(m) }
Tag type { id: Str }
";
    fine(
        types,
        &[
            "a fn (u: User): Int { any-map(u) }",
            "b fn (u: User): Int { any-key(u) }",
            "c fn (u: User): Int { or-str(u) }",
            "d fn (u: User): Int { maybe(u) }",
            "e fn (u: User): Int { many([u]) }",
            "f fn (t: Tag): Int { strs(t) }",
            "g any-map(User({id: \"a\"}))",
        ],
    );
    refused(
        types,
        &[
            (
                "P type { n: Int }\na fn (p: P): Int { strs(p) }",
                "type-mismatch",
            ),
            ("a strs({n: 1})", "type-mismatch"),
        ],
    );
}

/// C4: a flow with named branches gives a Map of them, not one branch's
/// value.
#[test]
fn a_flow_of_named_branches_is_a_map_of_them() {
    let types = "up fn (s: Str): Str { uppercase(s) }
inc fn (n: Int): Int { add(n, 1) }
U type { n: Str }
nm fn (u: U): Str { u.n }
";
    fine(
        types,
        &[
            "r parallel { a 1  b \"x\" }",
            "a up(r.b)",
            "b inc(r.a)",
            "c cond-all { true => x { 1 } true => y { \"s\" } }",
            "d up(c.y)",
            "e parallel { user U({n: \"a\"})  order 1.5 }",
            "f nm(e.user)",
        ],
    );
    refused(
        types,
        &[
            ("r parallel { a 1  b \"x\" }\na up(r.a)", "type-mismatch"),
            (
                "e parallel { user U({n: \"a\"})  order 1.5 }\na nm(e.order)",
                "type-mismatch",
            ),
        ],
    );
}

/// C6 and C17: where a value's own type or its items choose the overload
/// at run time, the call may return what any of them does.
#[test]
fn a_call_that_chooses_at_run_time_returns_what_any_overload_does() {
    let types = "Draft type { id: Int }
Paid type { id: Int }
Pos type Int where gt(%, 0)
Usd type Int
Eur type Int
Lvl type \"a\" | \"b\"
td fn (d: Draft): Str { \"draft\" }
tp fn (p: Paid): Str { \"paid\" }
pos fn (u: Pos): Draft { Draft({id: 1}) }, (e: Int): Paid { Paid({id: 2}) }
usd fn (u: Usd): Draft { Draft({id: 1}) }, (e: Eur): Paid { Paid({id: 2}) }
lvl fn (u: Lvl): Draft { Draft({id: 1}) }, (e: Str): Paid { Paid({id: 2}) }
both fn (u: Pos): Draft { Draft({id: 1}) }, (e: Int): Draft { Draft({id: 2}) }
exact fn (u: Str): Draft { Draft({id: 1}) }, (e: Int): Paid { Paid({id: 2}) }
of-map fn (u: Map): Draft { Draft({id: 1}) }, (e: Draft): Paid { Paid({id: 2}) }
";
    fine(
        types,
        &[
            "a td(pos(5))",
            "b tp(pos(-5))",
            "c td(usd(Usd(1)))",
            "d tp(usd(Eur(1)))",
            "e td(lvl(\"a\"))",
            "f td(both(5))",
            // A plain Map may stand for the record a parameter declares.
            "g fn (d: Draft): Str { td(of-map(d)) }",
            "h fn (d: Draft): Str { tp(of-map(d)) }",
        ],
    );
    refused(
        types,
        &[
            // Every overload agrees, or the argument's type tells.
            ("a tp(both(5))", "type-mismatch"),
            ("a tp(exact(\"x\"))", "type-mismatch"),
            ("a td(exact(1))", "type-mismatch"),
        ],
    );
}

/// A literal union's members tell whether it takes an argument, so a tie
/// it has no part in is still reported.
#[test]
fn a_tie_that_no_alias_breaks_is_ambiguous() {
    let types = "Status type \"a\" | \"b\"
Other type \"c\" | \"d\"
Usd type Int
Eur type Int
h fn (x: Status | Int): Str { \"si\" }, (x: Other | Int): Str { \"oi\" }
k fn (x: Usd): Str { \"usd\" }, (x: Eur): Str { \"eur\" }
";
    let ambiguous = |call: &str| warnings(&format!("{types}{call}\n"), "ambiguous-overload").len();
    assert_eq!(ambiguous("a h(1)"), 1);
    assert_eq!(ambiguous("a h(\"a\")"), 0);
    assert_eq!(ambiguous("a k(Usd(1))"), 0);
}

/// C7: a whole Dec converts at an Int. One that isn't, written there, is
/// still an error.
#[test]
fn a_dec_passes_at_an_int_when_it_may_be_whole() {
    let types = "Meters type Int
Pos type Int where gt(%, 0)
P type { n: Int }
E enum { V(Int) }
int fn (n: Int): Int { n }
or-str fn (n: Int | Str): Any { n }
pos fn (n: Pos): Int { n }
";
    fine(
        types,
        &[
            "a int(5.0)",
            "b Meters(5.0)",
            "c P({n: 5.0})",
            "d P(n: 5.0)",
            "e E.V(5.0)",
            "f or-str(5.0)",
            "g pos(5.0)",
            "h: Pos 5.0",
            "i fn (d: Dec): Int { int(mul(d, 2.0)) }",
            "j fn (d: Dec): Any { range(0, d) }",
            "k 5.0 |> int()",
        ],
    );
    refused(
        types,
        &[
            ("a int(5.5)", "type-mismatch"),
            ("a 5.5 |> int()", "type-mismatch"),
            ("a Meters(5.5)", "type-mismatch"),
            ("a P({n: 5.5})", "type-mismatch"),
            ("a E.V(5.5)", "type-mismatch"),
            ("a or-str(5.5)", "type-mismatch"),
            ("a pos(-5.0)", "constraint-violation"),
        ],
    );
}

/// C7: a binding, field or return value of a refinement converts as a
/// parameter does, so its annotation is met. One that no `where` refines
/// isn't checked at run time, and the Dec stays one.
#[test]
fn a_whole_dec_meets_the_annotation_of_a_refinement() {
    let types = "::test ns\nPos type Int where gt(%, 0)\nP2 type Pos\n";
    let mismatches = |line: &str| {
        let (errors, warnings) = compile_files(&[("test.hot", &format!("{types}{line}\n"))]);
        assert!(errors.is_empty(), "{line}: {errors:?}");
        warnings
            .iter()
            .filter(|w| w.code() == "annotation-mismatch")
            .count()
    };
    for line in [
        "a: Pos 5.0",
        "a: Pos? 5.0",
        "a: P2 5.0",
        "a: Int where gt(%, 0) 5.0",
        "a fn (d: Dec): Pos { d }",
    ] {
        assert_eq!(mismatches(line), 0, "{line}");
    }
    for line in ["a: Pos 5.5", "a: Int 5.0", "a: Pos \"x\""] {
        assert_eq!(mismatches(line), 1, "{line}");
    }
}

/// C8: a function value fits by what it takes and returns.
#[test]
fn a_function_value_fits_what_calls_it() {
    let types = "E enum { A(Int), B }
U type { n: Str }
Money type Int
int fn (f: Fn<Int, Int>, x: Int): Int { f(x) }
len fn (f: Fn<Str, Int>, s: Str): Int { f(s) }
e fn (f: Fn<Int, E>): Any { f(1) }
u fn (f: Fn<Map, U>): Any { f({n: \"a\"}) }
money fn (f: Fn<Int, Money>): Any { f(1) }
up fn (f: Fn<Str, Str>, s: Str): Str { f(s) }
";
    fine(
        types,
        &[
            "a int(abs, -4)",
            "b len(length, \"a\")",
            "c len(Int, \"4\")",
            "d e(E.A)",
            "f u(U)",
            "g money(Money)",
            "h fn (): Any { e(E.A) }",
            "i up(uppercase, \"a\")",
        ],
    );
    refused(
        types,
        &[
            ("s fn (x: Str): Int { 1 }\na int(s, 1)", "type-mismatch"),
            ("a e(uppercase)", "type-mismatch"),
        ],
    );
}

/// C9: a value a condition finds isn't null, or is of a type, is that in
/// the branch it guards. `T | Null` is `T?`.
#[test]
fn a_condition_narrows_the_branch_it_guards() {
    let types = "U type { n: Str }
nm fn (u: U): Str { u.n }
up fn (s: Str): Str { uppercase(s) }
find fn (id: Int): U? { if(eq(id, 1), U({n: \"a\"}), null) }
find2 fn (id: Int): U | Null { if(eq(id, 1), U({n: \"a\"}), null) }
B type { m: Str }
one fn (i: Int): U | B { if(eq(i, 1), U({n: \"a\"}), B({m: \"b\"})) }
u find(1)
v find2(1)
w one(1)
x: Str? \"a\"
y: Int | Str \"a\"
";
    fine(
        types,
        &[
            "a if(is-some(x), up(x), \"none\")",
            "b if(is-null(x), \"none\", up(x))",
            "c cond { is-null(x) => { \"n\" } => { up(x) } }",
            "d if(is-null(u), \"none\", nm(u))",
            "e if(is-null(v), \"none\", nm(v))",
            "f if(is-type(w, U), nm(w), \"other\")",
            "g if(is-str(y), up(y), \"none\")",
            "h and(is-some(x), up(x))",
            "i or(is-null(x), up(x))",
            "j up(or(x, \"z\"))",
        ],
    );
    refused(
        types,
        &[
            ("a if(is-null(x), up(x), \"none\")", "type-mismatch"),
            ("a if(is-some(x), \"none\", up(x))", "type-mismatch"),
            ("a nm(w)", "type-mismatch"),
            ("a up(y)", "type-mismatch"),
            ("a if(is-type(w, U), \"other\", nm(w))", "type-mismatch"),
            // What the test found ends with the call it guards.
            ("a if(is-str(y), 1, 2)\nb up(y)", "type-mismatch"),
        ],
    );
}

/// C10: a parameter or binding that takes a function's or type's name is
/// what a call of the name reaches.
#[test]
fn a_literal_is_checked_against_the_function_a_call_reaches() {
    let types = "Port type Int where between(%, 1, 65535)
listen fn (port: Port): Str { `p${port}` }
";
    fine(
        types,
        &[
            "a fn (listen: Fn): Any { listen(0) }",
            "b fn (): Any {
  listen (x) { add(x, 5) }
  listen(0) }",
            "c map([(x) { mul(x, 2) }], (listen) { listen(0) })",
            "d fn (Port: Fn): Any { Port(0) }",
            "e fn (x: Any): Any { match x { Fn (listen) => { listen(0) } _ => { 1 } } }",
        ],
    );
    refused(
        types,
        &[
            ("a listen(0)", "constraint-violation"),
            ("a fn (x: Fn): Any { listen(0) }", "constraint-violation"),
            // A name's scope ends with the block that binds it.
            (
                "a fn (): Any { map([1], (listen) { listen })
  listen(0) }",
                "constraint-violation",
            ),
            (
                "a fn (b: Bool): Any { cond { b => {
  listen 1
  listen } => { listen(0) } } }",
                "constraint-violation",
            ),
        ],
    );
}

/// C10: what a `where` predicate calls through a parameter isn't the
/// function of the parameter's name.
#[test]
fn a_predicate_calls_its_own_parameters() {
    fine(
        "by fn (x: Int, send: Fn): Bool { send(x) }",
        &["T type Int where by(%, (n) { gt(n, 0) })"],
    );
    refused(
        "by fn (x: Int, f: Fn): Bool { send(\"e\", {x: x}) }",
        &[(
            "T type Int where by(%, (n) { gt(n, 0) })",
            "impure-constraint",
        )],
    );
}

/// C11: a type's own constructor calls its other constructors.
#[test]
fn a_constructor_calls_its_siblings() {
    let types = "Range type { start: Int, end: Int }
fn
(end: Int): Range { Range(0, end) },
(start: Int, end: Int): Range { Range({start: start, end: end}) }
";
    fine(types, &["a Range(10)", "b Range(1, 2)"]);
    refused(
        types,
        &[
            ("a Range(1, 2, 3)", "arity-mismatch"),
            ("a Range(1, \"x\")", "type-mismatch"),
        ],
    );
    refused(
        "",
        &[(
            "Range type { start: Int, end: Int }
fn
(end: Int): Range { Range(0, 1, end) },
(start: Int, end: Int): Range { Range({start: start, end: end}) }",
            "arity-mismatch",
        )],
    );
}

/// C12: a field or payload of a type with constructors of its own is built
/// through the one that takes the value.
#[test]
fn a_field_takes_what_a_constructor_of_its_type_does() {
    let types = "Label type Str
fn (n: Int): Label { Label(Str(n)) }
E enum { V(Label) }
R type { l: Label }
O type { l: Label? }
V type { l: Vec<Label> }
";
    fine(
        types,
        &[
            "a E.V(5)",
            "b R({l: 5})",
            "c R(l: 5)",
            "d O({l: 5})",
            "e V({l: [5]})",
            "f fn (n: Int): R { R({l: n}) }",
        ],
    );
    refused(
        "Plain type Str\nR type { l: Plain }\nE enum { V(Plain) }",
        &[
            ("a R({l: 5})", "type-mismatch"),
            ("a E.V(5)", "type-mismatch"),
        ],
    );
}

/// C13: a literal is checked as the call would check it at run time.
#[test]
fn a_literal_is_checked_as_the_call_takes_it() {
    let types = "Port type Int where between(%, 1, 65535)
f fn (x: Port): Str { \"one\" }, (a: Int, b: Int): Str { \"two\" }
g fn (x: Port): Str { \"one\" }, (a: Int, b: Int, c: Int): Str { \"three\" }
Dd type { a: Dec, b: Dec } where eq(%.a, %.b)
Ii type { a: Int, b: Int } where eq(%.a, %.b)
Pct type Int where gt(%, 0)
Pct type fn (n: Int): Pct { x abs(n)
  Pct(x) }
Txt type Int where gt(%, 0)
Txt type fn (s: Str): Txt { Txt(Int(s)) }
xs [1, 2]
";
    fine(
        types,
        &[
            // The piped value is the first of two arguments.
            "a 5 |> f(0)",
            // How many arguments a spread gives isn't known.
            "b g(...xs, 0)",
            // The invariant reads the fields as the record holds them.
            "c Dd({a: 5, b: 5.0})",
            "d Ii(a: 5, b: 5.0)",
            // A constructor of its own takes the literal.
            "e Pct(-5)",
        ],
    );
    refused(
        types,
        &[
            ("a f(0)", "constraint-violation"),
            ("a 0 |> f()", "constraint-violation"),
            ("a Dd({a: 5, b: 6.0})", "constraint-violation"),
            ("a Ii(a: 5, b: 6.0)", "constraint-violation"),
            ("a Port(0)", "constraint-violation"),
            ("a 0 |> Port()", "constraint-violation"),
            // The constructor of its own takes no Int.
            ("a Txt(-5)", "constraint-violation"),
            // `1` is a value of `1 | 2` and not of `1.0 | 2.0`.
            ("a: 1.0 | 2.0 1", "constraint-violation"),
        ],
    );
}

/// C14: an arrow converts a declared type over a built-in one.
#[test]
fn an_arrow_from_a_declared_type_applies() {
    let types = "Money type Dec
Money -> Str fn (m: Money): Str { `$${m}` }
Usd type Int
Rec type { a: Int }
Usd -> Rec fn (u: Usd): Rec { Rec({a: Int(u)}) }
Eur type Int
show fn (s: Str): Str { s }
maybe fn (s: Str?): Str? { s }
rec fn (r: Rec): Int { r.a }
";
    fine(
        types,
        &["a show(Money(5.0))", "b rec(Usd(4))", "c maybe(Money(5.0))"],
    );
    refused(
        types,
        &[
            ("a show(Usd(4))", "type-mismatch"),
            ("a rec(Eur(4))", "type-mismatch"),
            ("a rec(4)", "type-mismatch"),
        ],
    );
}

/// C18: a pipe into a constructor is checked as the call of it is.
#[test]
fn a_pipe_into_a_constructor_is_checked_as_the_call() {
    let types = "Draft type { t: Str }
S enum { V(Int), D(Draft) }
R type Str
R fn (a: Int, b: Int): R { R(`${a}${b}`) }
";
    fine(
        types,
        &[
            "a {t: \"x\"} |> Draft()",
            "b 1 |> S.V()",
            "c {t: \"x\"} |> S.D()",
            "d 1 |> R(2)",
            "e fn (m: Map): Any { m |> Draft() }",
        ],
    );
    for (piped, called) in [
        ("{} |> Draft()", "Draft({})"),
        ("{t: 5} |> Draft()", "Draft({t: 5})"),
        ("\"abc\" |> Draft()", "Draft(\"abc\")"),
        ("{t: 5} |> S.D()", "S.D({t: 5})"),
        ("\"abc\" |> S.V()", "S.V(\"abc\")"),
        ("1 |> R(\"x\")", "R(1, \"x\")"),
        ("1 |> R(2, 3)", "R(1, 2, 3)"),
        ("1 |> S.V(2)", "S.V(1, 2)"),
    ] {
        let codes = |call: &str| -> Vec<&'static str> {
            let (errors, _) = check(&format!("{types}\na fn (): Any {{ {call} }}\n"));
            errors.iter().map(CompilerError::code).collect()
        };
        let expected = codes(called);
        assert!(!expected.is_empty(), "{called} should be reported");
        assert_eq!(codes(piped), expected, "{piped}");
    }
}

/// C16: aliases that name each other many times over, and unions that hold
/// each other, stay small.
#[test]
fn nested_aliases_do_not_multiply() {
    let mut source = String::from("T0 type { a: Int }\nU0 type Int | Str\n");
    for i in 1..=60 {
        let before = i - 1;
        source.push_str(&format!(
            "T{i} type Map<Str, T{before}> | Vec<T{before}>\nU{i} type {{ a: U{before}, b: U{before}, c: Vec<U{before}> }}\n"
        ));
    }
    source.push_str(
        "f fn (t: T60, u: U60): Any { [t, u] }\ng fn (t: T60, u: U60): Any { f(t, u) }\n",
    );
    let (errors, _) = check(&source);
    assert!(errors.is_empty(), "{errors:#?}");
    // One that is wrong is still found.
    refused(
        &source,
        &[("a fn (u: U60): Any { f(1, u) }", "type-mismatch")],
    );
}

/// C20: an arm of a closed literal union naming a literal it doesn't have.
#[test]
fn a_literal_arm_outside_the_union_warns() {
    let source = "L type \"a\" | \"b\"
f fn match (l: L): Any { \"a\" => { 1 } \"c\" => { 2 } \"b\" => { 3 } }
";
    let found = warnings(source, "arm-never-matches");
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(
        found[0].contains("\"c\" isn't one of the values of `L`"),
        "{found:?}"
    );
    for fine in [
        "L type \"a\" | \"b\"\nf fn match (l: L): Any { \"a\" => { 1 } \"b\" => { 3 } }\n",
        "L type \"a\" | \"b\"\nf fn match (l: L): Any { \"a\" | \"c\" => { 1 } \"b\" => { 3 } }\n",
        "L type open \"a\" | \"b\"\nf fn match (l: L): Any { \"a\" => { 1 } \"c\" => { 2 } _ => { 3 } }\n",
        "L type \"a\" | \"b\"\nf fn match (l: L): Any { null => { 0 } \"a\" => { 1 } \"b\" => { 3 } }\n",
    ] {
        assert!(warnings(fine, "arm-never-matches").is_empty(), "{fine}");
    }
}

/// C20: two types over one built-in type are named once in a message.
#[test]
fn a_message_names_each_type_once() {
    let (errors, _) =
        check("Usd type Int\nEur type Int\ng fn (x: Usd | Eur | Str): Any { x }\na g(true)\n");
    assert_eq!(errors.len(), 1, "{errors:#?}");
    let shown = format!("{:?}", errors[0]);
    assert!(shown.contains("expected Int | Str, got Bool"), "{shown}");
}

/// C20: an arrow inside a body is reported once, with nothing about the
/// types of the body it names.
#[test]
fn a_nested_arrow_is_reported_once() {
    refused(
        "",
        &[(
            "f fn (): Any {
  A type { v: Int }
  B type { v: Int }
  A -> B fn (a: A): B { B({v: a.v}) }
  1
}",
            "nested-type-implementation",
        )],
    );
}

/// P11: a lambda or function value as a pipe stage gives what it returns.
#[test]
fn a_function_stage_gives_what_it_returns() {
    fine(
        "inc fn (n: Int): Int { add(n, 1) }",
        &[
            "a 1 |> (x) { add(x, 1) } |> add(2)",
            "b 1 |> (x: Int): Str { Str(x) } |> uppercase()",
            "c 1 |> inc |> inc",
        ],
    );
    refused(
        "inc fn (n: Int): Int { add(n, 1) }",
        &[
            ("a \"x\" |> inc()", "type-mismatch"),
            (
                "a 1 |> (x: Int): Str { Str(x) } |> inc(2)",
                "arity-mismatch",
            ),
        ],
    );
}

/// VM-14: an enum's name makes nothing: only its variants do.
#[test]
fn an_enum_cannot_be_called() {
    let types = "Dir enum { Up, Down }
Shape enum { Circle(Int), Dot }
Own enum { A(Int), B }
Own type fn (n: Int): Own { Own.A(n) }
";
    fine(
        types,
        &[
            "a Dir.Up",
            "b Shape.Circle(1)",
            "c Own(1)",
            "d is-type(a, Dir)",
            "e fn (Dir: Fn): Any { Dir(1) }",
        ],
    );
    refused(
        types,
        &[
            ("a Dir(\"Up\")", "enum-not-callable"),
            ("a Shape(1)", "enum-not-callable"),
            ("a fn (): Any { Shape({Circle: 1}) }", "enum-not-callable"),
            ("a 1 |> Shape()", "enum-not-callable"),
        ],
    );
}

/// A `match` with no arm that names `Result` consumes its subject, so an arm
/// is held against what an Ok gives, and `_` takes no Err.
#[test]
fn a_match_without_a_result_arm_is_checked_by_the_ok_value() {
    let dirs = "Dir enum { Up, Down }
find fn (n: Int): Result<Dir, Str> { ok(Dir.Up) }
";
    fine(
        dirs,
        &["a fn (): Int { match find(1) { Dir.Up => { 1 } Dir.Down => { 2 } } }"],
    );
    refused(
        dirs,
        &[
            (
                "a fn (): Int { match find(1) { Dir.Up => { 1 } } }",
                "non-exhaustive-match",
            ),
            (
                "a fn (): Int { match find(1) { Dir.Up => { 1 } Result.Err => { 2 } } }",
                "non-exhaustive-match",
            ),
        ],
    );
}

#[test]
fn a_default_arm_that_seems_to_take_an_err_warns() {
    let code = "unhandled-err";
    for source in [
        "a fn (): Str { match err(\"no\") { 3 => { \"three\" } _ => { \"failed\" } } }",
        "a fn (r: Result<Int, Str>): Str { match r { 3 => { \"three\" } => { \"failed\" } } }",
        "a fn (r: Result<Int, Str>): Str { match r { 3 => { \"three\" } Any => { \"failed\" } } }",
    ] {
        assert_eq!(warnings(source, code).len(), 1, "{source}");
    }
    for source in [
        "a fn (): Str { match ok(3) { 3 => { \"three\" } _ => { \"other\" } } }",
        "a fn (r: Any): Str { match r { 3 => { \"three\" } _ => { \"other\" } } }",
        "a fn (r: Int): Str { match r { 3 => { \"three\" } _ => { \"other\" } } }",
        "a fn (r: Result<Int, Str>): Str { match r { Result.Err => { \"no\" } _ => { \"other\" } } }",
    ] {
        assert_eq!(warnings(source, code), Vec::<String>::new(), "{source}");
    }
}

#[test]
fn an_arm_after_one_that_takes_every_value_warns() {
    let code = "arm-never-matches";
    for source in [
        "a fn (n: Any): Int { match n { _ => { 1 } 3 => { 2 } } }",
        "a fn (n: Any): Int { match n { Int => { 1 } 3 => { 2 } _ => { 3 } } }",
        "a fn (n: Any): Int { match n { 3 => { 1 } 3 => { 2 } _ => { 3 } } }",
        "a fn (n: Int): Int { match n { \"a\" => { 1 } _ => { 2 } } }",
        "a fn (n: Int): Int { match n { Str => { 1 } _ => { 2 } } }",
    ] {
        assert_eq!(warnings(source, code).len(), 1, "{source}");
    }
    for source in [
        "a fn (n: Any): Int { match n { 3 => { 1 } Int => { 2 } _ => { 3 } } }",
        "a fn (n: Any): Any { match-all n { Int => { 1 } 3 => { 2 } } }",
        "a fn (n: Int): Int { match n { 3.0 => { 1 } _ => { 2 } } }",
    ] {
        assert_eq!(warnings(source, code), Vec::<String>::new(), "{source}");
    }
}

/// A function given to a lazy parameter is the result, so one whose result
/// is dropped never runs.
#[test]
fn a_function_that_is_never_called_warns() {
    let code = "function-never-called";
    for source in [
        "a fn (c: Bool): Int { if(c, () { println(1) })\n 1 }",
        "a fn (c: Bool): Int { if(c, 1, () { 2 }) }",
        "a fn (c: Bool): Int { n: Int if(c, () { 1 }, 2)\n n }",
    ] {
        let (_, found) = check(source);
        let found = found.iter().filter(|w| w.code() == code).count();
        assert_eq!(found, 1, "{source}");
    }
    for source in [
        "a fn (c: Bool): Any { if(c, () { 1 }, () { 2 }) }",
        "a fn (c: Bool): Fn { if(c, () { 1 }, () { 2 }) }",
        "a fn (c: Bool): Int { f if(c, () { 1 }, () { 2 })\n f() }",
        "a fn (c: Bool): Int { if(c, { println(1) })\n 1 }",
    ] {
        assert_eq!(warnings(source, code), Vec::<String>::new(), "{source}");
    }
}

/// A whole Dec converts to the Int a parameter's `Vec` or `Map` holds.
#[test]
fn a_whole_dec_fits_a_container_of_ints() {
    let takes = "Pos type Int where gt(%, 0)
ints fn (v: Vec<Int>): Int { length(v) }
sizes fn (v: Vec<Pos>): Int { length(v) }
counts fn (m: Map<Str, Int>): Int { length(m) }
";
    fine(
        takes,
        &[
            "a ints([5.0, 1])",
            "b sizes([5.0])",
            "c counts({a: 5.0})",
            "d ints([])",
        ],
    );
    refused(
        takes,
        &[
            ("a ints([5.5])", "type-mismatch"),
            ("b counts({a: 5.5})", "type-mismatch"),
            ("c ints([\"a\"])", "type-mismatch"),
        ],
    );
}
