use super::*;
use ahash::AHashMap;

#[test]
fn test_removed_result_modifier_syntax_errors() {
    // |map/|vec/|one were removed in Hot 2.6.0; the parser gives a
    // targeted migration hint instead of a generic parse error.
    for src in [
        "x cond|map {\n    true => m { 1 }\n}",
        "x cond-all|vec {\n    true => m { 1 }\n}",
        "x parallel|one {\n    a 1\n}",
        "x 5 |> add(2) |one",
        "x match|map v {\n    _ => { 1 }\n}",
    ] {
        let result = parse_hot(src);
        let err = format!("{:?}", result.expect_err(src));
        assert!(
            err.contains("removed in Hot 2.6.0"),
            "expected migration hint for {:?}, got: {}",
            src,
            err
        );
    }
}

// A qualified type ends at its name. The `::` after it starts the value:
// read as more of the type, it left `x` bound to `(1)` and the function
// never called.
#[test]
fn test_qualified_annotation_ends_at_its_name() {
    for (src, annotation) in [
        ("x: ::net/Port ::net/parse(1)", "::net/Port"),
        ("x: ::net/Port? ::net/parse(1)", "::net/Port?"),
        ("x: ::net/Reply.Ok ::net/parse(1)", "::net/Reply.Ok"),
        ("x: Vec<::net/Port> ::net/parse(1)", "Vec<::net/Port>"),
        ("x: ::a::b/Port | Str ::a::b/parse(1)", "::a::b/Port | Str"),
    ] {
        let program = parse_hot(src).expect(src);
        let default_ns = &program.namespaces[&NsPath::new()];
        let (var, value) = default_ns
            .scope
            .vars
            .iter()
            .find(|(var, _)| var.sym.name() == "x")
            .expect("x should exist");
        assert_eq!(var.type_annotation.as_deref(), Some(annotation), "{src}");
        let Value::FnCall(call) = value else {
            panic!("expected a call as the value of {src:?}, got {value:?}");
        };
        assert!(
            matches!(&*call.function, Value::Ref(Ref::Ns(ns_ref))
                if ns_ref.function_name.as_deref() == Some("parse")),
            "expected a call of `parse` in {src:?}, got {:?}",
            call.function
        );
    }
}

#[test]
fn test_typed_bindings_in_value_position_blocks() {
    // `name: Type value` must parse anywhere a block statement can
    // appear, not just in function bodies. The one exception is a
    // block's FIRST statement, where `name:` is a map literal by the
    // documented disambiguation rule.
    for src in [
        // cond arm block
        "r cond {\n    true => m {\n        y 1\n        x: Int 5\n        add(x, y)\n    }\n}",
        // value-position serial flow
        "v serial {\n    x: Int 5\n    x\n}",
        // nested flow-shape annotation inside an arm block
        "r: All<Map> cond {\n    true => m {\n        y 1\n        inner: All<Map> serial { a 1 b 2 }\n        inner\n    }\n}",
    ] {
        let result = parse_hot(src);
        assert!(
            result.is_ok(),
            "expected {:?} to parse: {:?}",
            src,
            result.err()
        );
    }

    // First statement `name:` stays a map literal (documented ambiguity)
    let result = parse_hot("m {x: 1}");
    assert!(
        result.is_ok(),
        "leading name: is a map literal: {:?}",
        result.err()
    );
}

#[test]
fn test_plain_annotation_takes_single_value_on_collect_all_flows() {
    // A flow annotation states the type of the flow's result: All<...>
    // collects, any other type opts a collect-all flow out of collection
    // and takes the single final value.
    for src in [
        "x: Int parallel {\n    a 1\n}",
        "x: Str cond-all {\n    true => m { \"a\" }\n}",
        "x: Map parallel {\n    a {k: 1}\n}",
    ] {
        let program = parse_hot(src).expect(src);
        let default_ns = &program.namespaces[&NsPath::new()];
        let (_, value) = default_ns
            .scope
            .vars
            .iter()
            .find(|(var, _)| var.sym.name() == "x")
            .expect("x should exist");
        match value {
            Value::Flow(flow) => assert_eq!(
                flow.result_modifier,
                Some(ResultModifier::One),
                "plain annotation should set One on collect-all flow: {}",
                src
            ),
            other => panic!("expected flow, got {:?}", other),
        }
    }

    // On naturally-single flows a plain annotation is an ordinary type
    // check and sets no result modifier.
    for src in [
        "x: Int cond {\n    true => m { 1 }\n}",
        "x: Int serial {\n    a 1\n}",
        "x: Int 5 |> add(2)",
    ] {
        let program = parse_hot(src).expect(src);
        let default_ns = &program.namespaces[&NsPath::new()];
        let (_, value) = default_ns
            .scope
            .vars
            .iter()
            .find(|(var, _)| var.sym.name() == "x")
            .expect("x should exist");
        match value {
            Value::Flow(flow) => assert_eq!(
                flow.result_modifier, None,
                "plain annotation should not set a modifier on single-value flow: {}",
                src
            ),
            other => panic!("expected flow, got {:?}", other),
        }
    }
}

#[test]
fn test_spaced_paren_in_function_body_binds_a_lambda() {
    // `name (…)` with a space binds the parenthesized value in a function
    // body, as it does at top level; `name(…)` stays a call.
    let source = "g fn () {\n    h (x) { add(x, 1) }\n    k(2)\n    h(2)\n}";
    let program = parse_hot(source).expect("parses");
    let default_ns = &program.namespaces[&NsPath::new()];
    let body = default_ns
        .scope
        .vars
        .iter()
        .find_map(|(var, value)| match value {
            Value::Fn(defs) if var.sym.name() == "g" => Some(&defs[0].body),
            _ => None,
        })
        .expect("g is a function");
    let Value::Flow(flow) = body else {
        panic!("expected a serial body, got {:?}", body)
    };
    match &flow.expressions[0] {
        Value::MultipleValues(values) => {
            assert!(matches!(&values[0], Value::Ref(Ref::Var(v)) if v.var.sym.name() == "h"));
            assert!(
                matches!(&values[1], Value::Lambda(_)),
                "h should be bound to a lambda, got {:?}",
                values[1]
            );
        }
        other => panic!("expected `h (x) {{ … }}` to be a binding, got {:?}", other),
    }
    assert!(
        matches!(&flow.expressions[1], Value::FnCall(_)),
        "k(2) is a call"
    );
    assert!(
        matches!(&flow.expressions[2], Value::FnCall(_)),
        "h(2) is a call"
    );
}

#[test]
fn test_name_and_reference_alone_on_a_line_is_a_binding() {
    // `moved server` binds `moved` even when the next line starts with a
    // call or a deep path. Before, the parser read past the newline, kept
    // `moved` as a bare reference, and bound `server` to the next line.
    for next_line in ["take(moved)", "moved.port 2", "moved"] {
        let source =
            format!("g fn () {{\n    server {{port: 1}}\n    moved server\n    {next_line}\n}}");
        let program = parse_hot(&source).expect("parses");
        let default_ns = &program.namespaces[&NsPath::new()];
        let body = default_ns
            .scope
            .vars
            .iter()
            .find_map(|(var, value)| match value {
                Value::Fn(defs) if var.sym.name() == "g" => Some(&defs[0].body),
                _ => None,
            })
            .expect("g is a function");
        let Value::Flow(flow) = body else {
            panic!("expected a serial body, got {:?}", body)
        };
        assert_eq!(
            flow.expressions.len(),
            3,
            "three statements before `{next_line}`"
        );
        match &flow.expressions[1] {
            Value::MultipleValues(values) => {
                assert!(
                    matches!(&values[0], Value::Ref(Ref::Var(v)) if v.var.sym.name() == "moved")
                );
                assert!(
                    matches!(&values[1], Value::Ref(Ref::Var(v)) if v.var.sym.name() == "server"),
                    "moved should be bound to server before `{next_line}`, got {:?}",
                    values[1]
                );
            }
            other => panic!(
                "expected `moved server` to be a binding before `{next_line}`, got {:?}",
                other
            ),
        }
    }

    // Names on separate lines stay separate expressions.
    let program = parse_hot("g fn () {\n    x 1\n    x\n    y\n}").expect("parses");
    let default_ns = &program.namespaces[&NsPath::new()];
    let Some(Value::Fn(defs)) = default_ns.scope.vars.values().next() else {
        panic!("g is a function")
    };
    let Value::Flow(flow) = &defs[0].body else {
        panic!("expected a serial body")
    };
    assert_eq!(flow.expressions.len(), 3);
    // `x` has a statement after it, so it sits in a block of its own: left
    // bare before `y`, the compiler would read the pair as the binding `x y`.
    assert!(lone_reference(&flow.expressions[1]).is_some_and(|name| name == "x"));
    assert!(matches!(&flow.expressions[2], Value::Ref(Ref::Var(v)) if v.var.sym.name() == "y"));
}

/// The name a statement refers to when it is a reference in a block of its
/// own, which is how a body keeps one that more statements follow.
fn lone_reference(statement: &Value) -> Option<&str> {
    match statement {
        Value::Flow(flow) => match flow.expressions.as_slice() {
            [Value::Ref(Ref::Var(reference))] => Some(reference.var.sym.name()),
            _ => None,
        },
        _ => None,
    }
}

#[test]
fn test_reference_alone_on_a_line_never_takes_the_next_statement() {
    // `m.xs[0]` then `println(..)` was read as the deep assignment
    // `m.xs[0] println(..)`, in a function body and in a lambda's.
    for source in [
        "g fn (m) {\n    m.xs[0]\n    println(\"after\")\n    m\n}",
        "g fn (m) {\n    m.a.b\n    println(\"after\")\n    m\n}",
        "g fn (m) {\n    m\n    println(\"after\")\n    m\n}",
        "g fn (m) {\n    f (m) {\n        m.a.b\n        println(\"after\")\n        m\n    }\n    f\n}",
    ] {
        let program = parse_hot(source).expect("parses");
        let default_ns = &program.namespaces[&NsPath::new()];
        let Some(Value::Fn(defs)) = default_ns.scope.vars.values().next() else {
            panic!("g is a function")
        };
        let Value::Flow(mut flow) = defs[0].body.clone() else {
            panic!("expected a serial body in {source}")
        };
        // The fourth source nests the statements in a lambda bound to `f`.
        if let Some(Value::MultipleValues(values)) = flow.expressions.first()
            && let Some(Value::Lambda(lambda)) = values.get(1)
            && let Value::Flow(inner) = lambda.body.as_ref()
        {
            flow = inner.clone();
        }
        assert_eq!(flow.expressions.len(), 3, "{source}");
        assert_eq!(lone_reference(&flow.expressions[0]), Some("m"), "{source}");
        assert!(matches!(&flow.expressions[1], Value::FnCall(_)), "{source}");
        // The last statement is the body's value and stays as written.
        assert!(
            matches!(&flow.expressions[2], Value::Ref(Ref::Var(_))),
            "{source}"
        );
    }

    // A pipe continued on the next line still pipes the reference, and a
    // value on the same line still binds it.
    let program = parse_hot("g fn (u) {\n    u.name\n        |> uppercase()\n}").expect("parses");
    let default_ns = &program.namespaces[&NsPath::new()];
    let Some(Value::Fn(defs)) = default_ns.scope.vars.values().next() else {
        panic!("g is a function")
    };
    assert!(
        format!("{:?}", defs[0].body).contains("Pipe"),
        "expected a pipe, got {:?}",
        defs[0].body
    );
}

#[test]
fn test_parameter_lists_can_span_lines() {
    // Parameter lists break across lines like call arguments do, with an
    // optional trailing comma, in function definitions and lambdas alike.
    let source = "\
create fn (
    customer: Str,
    cents: Int,
): Map {
    {customer: customer, cents: cents}
}

pick fn cond (
    lazy fallback: Any,
    ...rest
): Any {
    is-empty(rest) => { fallback }
    => { first(rest) }
}

scale (
    x: Int,
    factor: Int
) { mul(x, factor) }

total parallel (
    a,
    b,
) {
    sum add(a, b)
}
";
    let program = parse_hot(source).expect("parses");
    let default_ns = &program.namespaces[&NsPath::new()];
    let value_of = |name: &str| {
        default_ns
            .scope
            .vars
            .iter()
            .find_map(|(var, value)| (var.sym.name() == name).then_some(value))
            .unwrap_or_else(|| panic!("{name} is defined"))
    };
    let names = |args: &FnArgs| -> Vec<String> {
        args.args
            .iter()
            .map(|a| a.var.sym.name().to_string())
            .collect()
    };

    let Value::Fn(defs) = value_of("create") else {
        panic!("create is a function")
    };
    assert_eq!(names(&defs[0].args), ["customer", "cents"]);
    assert_eq!(defs[0].args.args[1].type_annotation.as_deref(), Some("Int"));
    assert_eq!(defs[0].return_type.as_deref(), Some("Map"));

    let Value::Fn(defs) = value_of("pick") else {
        panic!("pick is a function")
    };
    assert_eq!(names(&defs[0].args), ["fallback", "rest"]);
    assert!(defs[0].args.args[0].lazy);
    assert!(defs[0].args.variadic);

    let Value::Lambda(lambda) = value_of("scale") else {
        panic!("scale is a lambda")
    };
    assert_eq!(names(&lambda.args), ["x", "factor"]);

    let Value::Lambda(lambda) = value_of("total") else {
        panic!("total is a flow-based lambda")
    };
    assert_eq!(names(&lambda.args), ["a", "b"]);
    assert_eq!(lambda.flow_type, Some(FlowType::Parallel));
}

/// The hidden declarations a program's `where` clauses made, by name.
fn where_declarations(program: &Program) -> Vec<(String, &Value)> {
    program
        .namespaces
        .values()
        .flat_map(|ns| ns.scope.vars.iter())
        .filter(|(var, _)| var.sym.name().starts_with('$'))
        .map(|(var, value)| (var.sym.name().to_string(), value))
        .collect()
}

#[test]
fn test_where_clauses_declare_predicates_and_refinements() {
    let source = "\
Port type Int where between(%, 1, 65535)

Window type { start: Int, finish: Int }
    where lte(%.start, %.finish)

Shape enum { Dot, Line } where ne(%, null)

retry fn (attempt: Int where gt(%, 0)): Int where lte(%, 9) { attempt }

withdraw fn (amount: Int, balance: Int)
    where lte(%.amount, %.balance)
    : Int
{
    sub(balance, amount)
}

limit: Int 3 where gt(%, 0)
";
    let program = parse_hot(source).expect("parses");
    let ns = &program.namespaces[&NsPath::new()];
    let type_def = |name: &str| {
        ns.scope
            .vars
            .iter()
            .find_map(|(var, value)| match value {
                Value::TypeDef(def) if var.sym.name() == name => Some(def),
                _ => None,
            })
            .unwrap_or_else(|| panic!("{name} is a type"))
    };

    // Named declarations carry their own refinement.
    let port = type_def("Port");
    assert_eq!(port.type_alias, Some(TypeExpr::Builtin(BuiltinType::Int)));
    let refinement = port.refinement.as_ref().expect("Port is refined");
    assert_eq!(refinement.source, "between(%, 1, 65535)");
    assert!(refinement.predicate.contains("/$where-"));
    assert!(type_def("Window").refinement.is_some());
    assert!(type_def("Shape").refinement.is_some());

    // A function's precondition, and inline refinements on its parameter and
    // return types, which become hidden alias types.
    let Value::Fn(defs) = ns
        .scope
        .vars
        .iter()
        .find_map(|(var, value)| (var.sym.name() == "withdraw").then_some(value))
        .expect("withdraw")
    else {
        panic!("withdraw is a function")
    };
    assert_eq!(
        defs[0].precondition.as_ref().map(|r| r.source.as_str()),
        Some("lte(%.amount, %.balance)")
    );
    let Value::Fn(defs) = ns
        .scope
        .vars
        .iter()
        .find_map(|(var, value)| (var.sym.name() == "retry").then_some(value))
        .expect("retry")
    else {
        panic!("retry is a function")
    };
    let param_type = defs[0].args.args[0].type_annotation.clone().unwrap();
    let return_type = defs[0].return_type.clone().unwrap();
    assert!(param_type.starts_with("$Where-"), "{param_type}");
    assert!(return_type.starts_with("$Where-"), "{return_type}");
    assert_eq!(
        type_def(&param_type).type_alias,
        Some(TypeExpr::Builtin(BuiltinType::Int))
    );

    // A binding-level `where` refines the declared type.
    let limit = ns
        .scope
        .vars
        .keys()
        .find(|var| var.sym.name() == "limit")
        .expect("limit");
    assert!(
        limit
            .type_annotation
            .as_deref()
            .is_some_and(|t| t.starts_with("$Where-"))
    );

    // Every predicate is a hidden `::hot::type/predicate(...)` call, kept out
    // of docs.
    let predicates: Vec<_> = where_declarations(&program)
        .into_iter()
        .filter(|(name, _)| name.starts_with("$where-"))
        .collect();
    assert_eq!(predicates.len(), 7, "{predicates:?}");
    for (_, value) in predicates {
        assert!(matches!(value, Value::FnCall(_)));
    }
}

#[test]
fn test_where_clause_errors() {
    for (source, expected) in [
        ("x: Int where gt(%, 0) 3 where lt(%, 9)", "duplicate-where"),
        ("x: Int where gt(%, 0) where lt(%, 9) 3", "duplicate-where"),
        ("x 3 where gt(%, 0)", "where-requires-type"),
        (
            "f fn () {\n    x 3\n    where gt(%, 0)\n}",
            "where-requires-type",
        ),
        ("where 3", "can't name a variable"),
        (
            "P type Int where gt(x, 0)",
            "needs a predicate over the value",
        ),
        ("P type Int where gt(%2, 0)", "not `%2`"),
        (
            "P type Int where (a, b) { gt(a, b) }",
            "exactly one parameter",
        ),
        ("P type Int where", "Expected a predicate"),
        (
            "P type Int where gt(%, 0) where lt(%, 9)",
            "duplicate-where",
        ),
    ] {
        let err = format!("{:?}", parse_hot(source).expect_err(source));
        assert!(
            err.contains(expected),
            "expected {expected:?} for {source:?}, got: {err}"
        );
    }
}

#[test]
fn test_where_is_still_a_map_key() {
    let program = parse_hot("x {where: 1}").expect("parses");
    assert!(where_declarations(&program).is_empty());
}

#[test]
fn test_simple_variable() {
    let source = r#"x 42"#;
    let result = parse_hot(source);
    assert!(result.is_ok());
}

#[test]
fn test_function_definition() {
    let source = r#"add fn (a, b) { call-lib(::hot::math/add, [a, b]) }"#;
    let result = parse_hot(source);
    assert!(result.is_ok());
}

#[test]
fn test_metadata() {
    let source = r#"test_func meta ["test"] fn () 42"#;
    let result = parse_hot(source);
    assert!(result.is_ok());
}

#[test]
fn test_metadata_object_before_function() {
    let source = r#"add meta {core: true, doc: "Add two numbers"} fn (x, y) { call-lib(::hot::math/add, [x, y]) }"#;
    let result = parse_hot(source);
    if let Err(e) = &result {
        tracing::debug!("Parse error: {:?}", e);
    }
    assert!(result.is_ok());
}

#[test]
fn test_exact_math_hot_syntax() {
    // This is the exact syntax from math.hot that's failing
    let source = r#"is-pos meta {core: true, doc: "Return true if `x` is greater than zero"}
fn (x: Int | Dec): Bool { call-lib(::hot::math/gt, [x, 0]) }"#;
    let result = parse_hot(source);
    if let Err(e) = &result {
        tracing::debug!("Parse error for math.hot syntax: {:?}", e);
    }
    assert!(result.is_ok());
}

#[test]
fn test_metadata_with_newlines() {
    // Test the real Hot syntax with newlines between parts
    let source = r#"assertion-passed
meta {doc: "Increment passed assertion counters"}
fn () { 42 }"#;
    let result = parse_hot(source);
    if let Err(e) = &result {
        tracing::debug!("Parse error for metadata with newlines: {:?}", e);
    }
    assert!(result.is_ok());
}

#[test]
fn test_multiline_metadata_map() {
    // Test the exact pattern from test.hot that was initially failing
    let source = r#"run-tests
meta {
    doc: "Discover and run all test functions."
}
fn (capture-output) { 42 }"#;
    let result = parse_hot(source);
    if let Err(e) = &result {
        eprintln!("Parse error for multiline metadata: {:?}", e);
    }
    assert!(result.is_ok(), "Should parse multiline metadata map");
}

#[test]
fn test_multiline_metadata_map_with_file_context() {
    // Test using parse_hot_file like the engine does
    let source = r#"run-tests
meta {
    doc: "Discover and run all test functions."
}
fn (capture-output) { 42 }"#;
    let result = parse_hot_file(source, "test.hot");
    if let Err(e) = &result {
        eprintln!("Parse error for multiline metadata (file context): {:?}", e);
    }
    assert!(
        result.is_ok(),
        "Should parse multiline metadata map with file context"
    );
}

#[test]
fn test_metadata_with_comment() {
    // Test with comment before variable definition (like in test.hot)
    let source = r#"// Helper to increment a counter in context
assertion-passed
meta {doc: "Increment passed assertion counters"}
fn () { 42 }"#;
    let result = parse_hot(source);
    if let Err(e) = &result {
        tracing::debug!("Parse error for metadata with comment: {:?}", e);
    }
    assert!(result.is_ok());
}

#[test]
fn test_metadata_with_value_same_line() {
    // Test metadata with value on same line
    let source = r#"is-pos meta {core: true} fn (x) { call-lib(::hot::math/gt, [x, 0]) }"#;
    let result = parse_hot(source);
    if let Err(e) = &result {
        tracing::debug!("Parse error for metadata same line: {:?}", e);
    }
    assert!(result.is_ok());
}

#[test]
fn test_exact_test_hot_syntax() {
    let source = r#"increment-passed meta {doc: "Increment passed assertion counters"}
fn () {
    passed-count add(get-passed-count(), 1)
}"#;
    let result = parse_hot(source);
    if let Err(e) = &result {
        tracing::debug!("Parse error for test.hot syntax: {:?}", e);
    }
    assert!(result.is_ok());
}

#[test]
fn test_pipe_chain_parsing() {
    // Test the pipe chain syntax - simplified version
    let source = r#"test-functions namespaces()
|> mapcat(get-functions)
|> filter(is-test)"#;
    let result = parse_hot(source);
    if let Err(e) = &result {
        tracing::debug!("Parse error for pipe chain: {:?}", e);
    }
    assert!(result.is_ok());
}

#[test]
fn test_flexible_type_meta_fn_ordering() {
    // Test that meta, type, and fn parts can appear in any order

    // Order: meta then type (with fields and constructor)
    let source1 = r#"Duration
meta {doc: "A length of time"}
type {
    hours: Dec,
    minutes: Dec
}
fn (components: Map): Duration { components }"#;
    let result1 = parse_hot(source1);
    assert!(
        result1.is_ok(),
        "meta then type+fn failed: {:?}",
        result1.err()
    );

    // Order: type then meta (simple type alias)
    let source2 = r#"Day type
meta {doc: "Day time unit"}"#;
    let result2 = parse_hot(source2);
    assert!(
        result2.is_ok(),
        "type then meta failed: {:?}",
        result2.err()
    );

    // Verify the trailing meta is merged onto var.meta
    let program2 = result2.unwrap();
    let default_ns = &program2.namespaces[&NsPath::new()];
    let day_var = default_ns
        .scope
        .vars
        .iter()
        .find(|(v, _)| v.sym.name() == "Day");
    assert!(day_var.is_some(), "Day var not found");
    let (var, day_value) = day_var.unwrap();
    assert!(
        matches!(day_value, Value::TypeDef(_)),
        "Day should be a TypeDef"
    );
    assert!(
        var.meta.is_some(),
        "Day var should have meta attached (trailing meta merged onto var)"
    );

    // Order: type with braces then meta
    let source3 = r#"Person type {
    name: Str,
    age: Int
}
meta {doc: "A person record"}"#;
    let result3 = parse_hot(source3);
    assert!(
        result3.is_ok(),
        "type{{}} then meta failed: {:?}",
        result3.err()
    );

    // Order: type then meta then fn
    let source4 = r#"UserId type
meta {doc: "User identifier", core: true}
fn (id: Str): UserId { id }"#;
    let result4 = parse_hot(source4);
    assert!(
        result4.is_ok(),
        "type then meta then fn failed: {:?}",
        result4.err()
    );
}

/// Comprehensive Hot syntax parsing tests.
#[test]
fn test_basic_literals_and_assignments() {
    let source = r#"
        a 1.0
        b 2.0
        x [1, 2, 3]
        y [4, 5, 6]
        greeting "Hello"
        flag true
        empty null
        "#;

    let result = parse_hot(source);
    assert!(
        result.is_ok(),
        "Failed to parse basic literals: {:?}",
        result.err()
    );

    let program = result.unwrap();
    // Use the actual default namespace (empty path)
    let default_ns_path = NsPath::new();
    let default_ns = &program.namespaces[&default_ns_path];

    // Check that all variables were parsed
    let var_names: Vec<String> = default_ns
        .scope
        .vars
        .keys()
        .map(|var| var.sym.name().to_string())
        .collect();

    assert!(var_names.contains(&"a".to_string()));
    assert!(var_names.contains(&"greeting".to_string()));
    assert!(var_names.contains(&"x".to_string()));
}

#[test]
fn test_namespace_definition_and_switching() {
    let source = r#"::hot::test ns

        // Switch to another namespace
        ::hot::math ns

        x 42

        // Switch back
        ::hot::test ns

        y "hello""#;

    let result = parse_hot(source);
    assert!(
        result.is_ok(),
        "Failed to parse namespace definitions: {:?}",
        result.err()
    );

    let program = result.unwrap();

    // Should have both namespaces
    assert!(program.namespaces.contains_key(&NsPath(vec![
        NsPathPart::Sym(Sym::from("hot")),
        NsPathPart::Sym(Sym::from("test"))
    ])));
    assert!(program.namespaces.contains_key(&NsPath(vec![
        NsPathPart::Sym(Sym::from("hot")),
        NsPathPart::Sym(Sym::from("math"))
    ])));

    // Check variable assignments in correct namespaces
    let math_ns = &program.namespaces[&NsPath(vec![
        NsPathPart::Sym(Sym::from("hot")),
        NsPathPart::Sym(Sym::from("math")),
    ])];
    assert!(
        math_ns
            .scope
            .vars
            .iter()
            .any(|(var, _)| var.sym.name() == "x")
    );

    let test_ns = &program.namespaces[&NsPath(vec![
        NsPathPart::Sym(Sym::from("hot")),
        NsPathPart::Sym(Sym::from("test")),
    ])];
    assert!(
        test_ns
            .scope
            .vars
            .iter()
            .any(|(var, _)| var.sym.name() == "y")
    );
}

#[test]
fn test_bracket_deep_assignment() {
    // An adjacent bracket path followed by a value is deep assignment.
    let source = r#"
        // Integer, nested, dynamic, and literal-key paths
        a[0] 42
        nested[0][1] "value"
        selected[key] "value"
        keyed["name"] "value"

        // Vector literal with whitespace
        b [42, 43]

        // Deep path with dots
        config.database.host "localhost"
        config.database.port 5432
        "#;

    let result = parse_hot(source);
    assert!(
        result.is_ok(),
        "Failed to parse bracket deep assignment: {:?}",
        result.err()
    );

    let program = result.unwrap();
    // Use the actual default namespace (empty path)
    let default_ns_path = NsPath::new();
    let default_ns = &program.namespaces[&default_ns_path];

    // Check that deep path variables were parsed
    let has_deep_path_var = default_ns
        .scope
        .vars
        .keys()
        .any(|var| var.deep_set.is_some());
    assert!(has_deep_path_var, "Should have variables with deep paths");

    let dynamic = default_ns
        .scope
        .vars
        .keys()
        .find(|var| var.sym.name() == "selected")
        .expect("dynamic assignment variable");
    assert_eq!(
        dynamic.deep_set,
        Some(DeepPath::DynamicIndex("key".to_string()))
    );

    let keyed = default_ns
        .scope
        .vars
        .keys()
        .find(|var| var.sym.name() == "keyed")
        .expect("string-key assignment variable");
    assert_eq!(keyed.deep_set, Some(DeepPath::Key("name".to_string())));
}

#[test]
fn test_negative_literal_vector_index_is_rejected() {
    for source in ["items[-1] 42", "value items[-1]"] {
        let error = format!(
            "{:?}",
            parse_hot(source).expect_err("negative literal index must not parse")
        );
        assert!(
            error.contains("Vector indices cannot be negative"),
            "unexpected error for {source:?}: {error}"
        );
    }
}

#[test]
fn test_variable_and_function_references() {
    let source = r#"
        // Variable references
        x 42
        y x  // Reference to x

        // Namespace references
        math_add ::hot::math/add
        run_tests ::hot::test/run-tests
        "#;

    let result = parse_hot(source);
    assert!(
        result.is_ok(),
        "Failed to parse references: {:?}",
        result.err()
    );

    let program = result.unwrap();
    // Use the actual default namespace (empty path)
    let default_ns_path = NsPath::new();
    let default_ns = &program.namespaces[&default_ns_path];

    let vars: AHashMap<String, &Value> = default_ns
        .scope
        .vars
        .iter()
        .map(|(var, value)| (var.sym.name().to_string(), value))
        .collect();

    // Check variable reference
    if let Some(Value::Ref(Ref::Var(_))) = vars.get("y") {
        // Good - variable reference
    } else {
        panic!("y should be a variable reference");
    }

    // Check namespace reference
    if let Some(Value::Ref(Ref::Ns(_))) = vars.get("math_add") {
        // Good - namespace reference
    } else {
        panic!("math_add should be a namespace reference");
    }
}

#[test]
fn test_function_calls() {
    let source = r#"
        // Simple function call
        result1 add(1, 2)

        // Function call with namespace
        result2 ::hot::math/multiply(x, y)

        // Nested function calls
        result3 add(multiply(2, 3), divide(10, 2))

        // Function call with complex arguments
        result4 process({
            "data": [1, 2, 3],
            "config": {"mode": "fast"}
        })
        "#;

    let result = parse_hot(source);
    assert!(
        result.is_ok(),
        "Failed to parse function calls: {:?}",
        result.err()
    );

    let program = result.unwrap();
    // Use the actual default namespace (empty path)
    let default_ns_path = NsPath::new();
    let default_ns = &program.namespaces[&default_ns_path];

    let vars: AHashMap<String, &Value> = default_ns
        .scope
        .vars
        .iter()
        .map(|(var, value)| (var.sym.name().to_string(), value))
        .collect();

    // Check simple function call
    if let Some(Value::FnCall(_)) = vars.get("result1") {
        // Good - function call
    } else {
        panic!("result1 should be a function call");
    }

    // Check namespace function call
    if let Some(Value::FnCall(_)) = vars.get("result2") {
        // Good - function call
    } else {
        panic!("result2 should be a function call");
    }

    // Check nested function calls
    if let Some(Value::FnCall(_)) = vars.get("result3") {
        // Good - function call
    } else {
        panic!("result3 should be a function call");
    }
}

#[test]
fn test_function_definitions_based_on_v1() {
    let source = r#"
        newUser fn(name) {
            {"name": name}
        }

        // Flow function definition.
        processOrder fn serial(order, customer, options) {
            validated validateOrder(order, options.rules)
        }
        "#;

    let result = parse_hot(source);
    assert!(
        result.is_ok(),
        "Failed to parse function definitions: {:?}",
        result.err()
    );

    let program = result.unwrap();
    // Use the actual default namespace (empty path)
    let default_ns_path = NsPath::new();
    let default_ns = &program.namespaces[&default_ns_path];

    let var_names: Vec<String> = default_ns
        .scope
        .vars
        .keys()
        .map(|var| var.sym.name().to_string())
        .collect();

    assert!(var_names.contains(&"newUser".to_string()));
    assert!(var_names.contains(&"processOrder".to_string()));
}

#[test]
fn test_flow_definitions() {
    let source = r#"
        // Serial flow
        serial_flow serial {
            step1 process_data(input)
            step2 validate(step1)
            step3 save(step2)
        }

        // Parallel flow
        parallel_flow parallel {
            branch1 fast_process(data)
            branch2 slow_process(data)
            branch3 backup_process(data)
        }

        // Simple pipe flow
        pipe_result data |> process |> validate

        // Flow function
        flow_fn fn serial (data) {
            cleaned clean_data(data)
            validated validate_data(cleaned)
            processed process_data(validated)
        }
        "#;

    let result = parse_hot(source);
    assert!(result.is_ok(), "Failed to parse flows: {:?}", result.err());

    let program = result.unwrap();
    // Use the actual default namespace (empty path)
    let default_ns_path = NsPath::new();
    let default_ns = &program.namespaces[&default_ns_path];

    let vars: AHashMap<String, &Value> = default_ns
        .scope
        .vars
        .iter()
        .map(|(var, value)| (var.sym.name().to_string(), value))
        .collect();

    // Check serial flow
    if let Some(Value::Flow(flow)) = vars.get("serial_flow") {
        assert_eq!(flow.flow_type, FlowType::Serial);
    } else {
        panic!("serial_flow should be a serial flow");
    }

    // Check parallel flow
    if let Some(Value::Flow(flow)) = vars.get("parallel_flow") {
        assert_eq!(flow.flow_type, FlowType::Parallel);
    } else {
        panic!("parallel_flow should be a parallel flow");
    }

    // Check pipe flow result
    if vars.contains_key("pipe_result") {
        // Good - pipe flow parsed
    } else {
        panic!("pipe_result should exist");
    }

    // Check flow function
    if let Some(Value::Fn(_)) = vars.get("flow_fn") {
        // Good - function with flow
    } else {
        panic!("flow_fn should be a function definition");
    }
}

#[test]
fn test_bare_all_only_infers_collect_all_flows() {
    let source = r#"
        result: All cond-all {
            true => a { 1 }
            false => b { 2 }
        }
        "#;

    let program = parse_hot(source).expect("bare All should parse on cond-all");
    let default_ns_path = NsPath::new();
    let default_ns = &program.namespaces[&default_ns_path];
    let (_, value) = default_ns
        .scope
        .vars
        .iter()
        .find(|(var, _)| var.sym.name() == "result")
        .expect("result should exist");

    match value {
        Value::Flow(flow) => assert_eq!(flow.result_modifier, Some(ResultModifier::Map)),
        other => panic!("expected flow, got {:?}", other),
    }
}

#[test]
fn test_bare_all_rejected_on_ambiguous_flows() {
    let source = r#"
        result: All cond {
            true => { 1 }
            => { 2 }
        }
        "#;

    assert!(parse_hot(source).is_err(), "bare All should fail on cond");
}

#[test]
fn test_explicit_all_still_allowed_on_ambiguous_flows() {
    let source = r#"
        result: All<Vec> cond {
            true => { 1 }
            => { 2 }
        }
        "#;

    let program = parse_hot(source).expect("explicit All<Vec> should parse on cond");
    let default_ns_path = NsPath::new();
    let default_ns = &program.namespaces[&default_ns_path];
    let (_, value) = default_ns
        .scope
        .vars
        .iter()
        .find(|(var, _)| var.sym.name() == "result")
        .expect("result should exist");

    match value {
        Value::Flow(flow) => assert_eq!(flow.result_modifier, Some(ResultModifier::Vec)),
        other => panic!("expected flow, got {:?}", other),
    }
}

#[test]
fn test_all_return_annotation_shapes_a_single_flow_body() {
    let source = r#"
        trace fn (x: Int): All<Vec> { x |> add(1) |> mul(2) }
        bound fn (x: Int): All<Vec> {
            a x
            x |> add(1)
        }
        "#;

    let program = parse_hot(source).expect("annotated bodies should parse");
    let default_ns = &program.namespaces[&NsPath::new()];
    let body_of = |name: &str| match default_ns
        .scope
        .vars
        .iter()
        .find(|(var, _)| var.sym.name() == name)
    {
        Some((_, Value::Fn(defs))) => defs[0].body.clone(),
        other => panic!("expected fn {name}, got {other:?}"),
    };

    // One flow expression: the pipe collects, the serial body does not.
    match body_of("trace") {
        Value::Flow(body) => {
            assert_eq!(body.result_modifier, None);
            match body.expressions.as_slice() {
                [Value::Flow(pipe)] => {
                    assert_eq!(pipe.flow_type, FlowType::Pipe);
                    assert_eq!(pipe.result_modifier, Some(ResultModifier::Vec));
                }
                other => panic!("expected one pipe, got {other:?}"),
            }
        }
        other => panic!("expected flow body, got {other:?}"),
    }

    // A body with bindings stays a collecting serial flow.
    match body_of("bound") {
        Value::Flow(body) => assert_eq!(body.result_modifier, Some(ResultModifier::Vec)),
        other => panic!("expected flow body, got {other:?}"),
    }
}

#[test]
fn test_type_definitions_with_constructors() {
    let source = r#"
        // Simple type definitions (like time.hot)
        Nanosecond type

        Microsecond type

        // Type with struct and constructor functions (like Instant from time.hot)
        Instant type {epochNanoseconds: Int} fn
        (epoch-millis: Millisecond): Instant {
            call-lib(::hot::time/instant-from-millis, [epoch-millis])
        },
        (epoch-nanos: Nanosecond): Instant {
            call-lib(::hot::time/instant-from-nanos, [epoch-nanos])
        }
        "#;

    let result = parse_hot(source);
    assert!(
        result.is_ok(),
        "Failed to parse type definitions: {:?}",
        result.err()
    );

    let program = result.unwrap();
    // Use the actual default namespace (empty path)
    let default_ns_path = NsPath::new();
    let default_ns = &program.namespaces[&default_ns_path];

    let vars: AHashMap<String, &Value> = default_ns
        .scope
        .vars
        .iter()
        .map(|(var, value)| (var.sym.name().to_string(), value))
        .collect();

    // Check simple type definitions (like time.hot)
    if let Some(Value::TypeDef(_)) = vars.get("Nanosecond") {
        // Good - simple type definition
    } else {
        panic!("Nanosecond should be a type definition");
    }

    if let Some(Value::TypeDef(_)) = vars.get("Microsecond") {
        // Good - simple type definition
    } else {
        panic!("Microsecond should be a type definition");
    }

    // Check type with struct and constructor functions (like Instant)
    if let Some(Value::TypeDef(type_def)) = vars.get("Instant") {
        assert!(
            type_def.constructor_functions.is_some(),
            "Instant should have constructor functions"
        );
    } else {
        panic!("Instant should be a type definition");
    }
}

#[test]
fn test_type_implementations() {
    let source = r#"
        // Simple type implementation test
        TestType -> Int fn (x: TestType): Int { 42 }
        "#;

    let result = parse_hot(source);
    assert!(
        result.is_ok(),
        "Failed to parse type implementations: {:?}",
        result.err()
    );

    let program = result.unwrap();
    // Use the actual default namespace (empty path)
    let default_ns_path = NsPath::new();
    let default_ns = &program.namespaces[&default_ns_path];

    let vars: AHashMap<String, &Value> = default_ns
        .scope
        .vars
        .iter()
        .map(|(var, value)| (var.sym.name().to_string(), value))
        .collect();

    // Check simple type implementation - it's stored with the naming
    // convention `$impl_SourceType_TargetType@<position>`. The position
    // suffix lets two declarations with the same source/target pair
    // coexist (so the type checker can detect duplicate arrows).
    let impl_var = vars
        .iter()
        .find(|(name, _)| name.starts_with("$impl_TestType_Int@"));
    if let Some((_, Value::TypeImplementation(type_impl))) = impl_var {
        assert_eq!(type_impl.source_type, "TestType");
        assert_eq!(type_impl.target_type, "Int");
    } else {
        panic!(
            "Should have type implementation $impl_TestType_Int@..., but found variables: {:?}",
            vars.keys().collect::<Vec<_>>()
        );
    }
}

#[test]
fn test_email_workflow_from_v1() {
    // Simplified email workflow.
    let source = r#"::acme::email ns
        sendEmail ::postmark/emailWithTemplate
        sendSimple fn(to) {
            result sendEmail({
                "To": to
            })
        }"#;

    let result = parse_hot(source);
    assert!(
        result.is_ok(),
        "Failed to parse email workflow: {:?}",
        result.err()
    );

    let program = result.unwrap();

    // Should have the acme::email namespace
    let email_ns_path = NsPath::from_vec(vec![
        NsPathPart::Sym(Sym::from("acme")),
        NsPathPart::Sym(Sym::from("email")),
    ]);
    assert!(program.namespaces.contains_key(&email_ns_path));

    let email_ns = &program.namespaces[&email_ns_path];
    let var_names: Vec<String> = email_ns
        .scope
        .vars
        .keys()
        .map(|var| var.sym.name().to_string())
        .collect();

    assert!(var_names.contains(&"sendEmail".to_string()));
    assert!(var_names.contains(&"sendSimple".to_string()));
}

#[test]
fn test_function_call_with_map_from_v1() {
    // Function call with a map argument.
    let source = r#"
        result test({
            "key": "value"
        })
        "#;

    let result = parse_hot(source);
    assert!(
        result.is_ok(),
        "Failed to parse function call with map: {:?}",
        result.err()
    );

    let program = result.unwrap();
    // Use the actual default namespace (empty path)
    let default_ns_path = NsPath::new();
    let default_ns = &program.namespaces[&default_ns_path];

    // Should have the result variable
    let has_result = default_ns
        .scope
        .vars
        .keys()
        .any(|var| var.sym.name() == "result");
    assert!(has_result, "Should have result variable");
}

#[test]
fn test_empty_map_literal() {
    // Test that {} is parsed as an empty map, not a block expression
    let source = r#"
        empty-map {}
        also-empty {   }
        with-newlines {
        }
        "#;

    let result = parse_hot(source);
    assert!(
        result.is_ok(),
        "Failed to parse empty map literals: {:?}",
        result.err()
    );

    let program = result.unwrap();
    let default_ns_path = NsPath::new();
    let default_ns = &program.namespaces[&default_ns_path];

    // Should have all three variables
    let has_empty_map = default_ns
        .scope
        .vars
        .keys()
        .any(|var| var.sym.name() == "empty-map");
    let has_also_empty = default_ns
        .scope
        .vars
        .keys()
        .any(|var| var.sym.name() == "also-empty");
    let has_with_newlines = default_ns
        .scope
        .vars
        .keys()
        .any(|var| var.sym.name() == "with-newlines");

    assert!(has_empty_map, "Should have empty-map variable");
    assert!(has_also_empty, "Should have also-empty variable");
    assert!(has_with_newlines, "Should have with-newlines variable");

    // Verify they are actually empty maps (Val::Map with empty IndexMap)
    for var in default_ns.scope.vars.keys() {
        if matches!(var.sym.name(), "empty-map" | "also-empty" | "with-newlines") {
            let value = &default_ns.scope.vars[var];
            match value {
                crate::lang::ast::Value::Val(crate::val::Val::Map(map), _) => {
                    assert!(map.is_empty(), "Map for {} should be empty", var.sym.name());
                }
                _ => panic!(
                    "Expected empty Val::Map for {}, got {:?}",
                    var.sym.name(),
                    value
                ),
            }
        }
    }
}

#[test]
fn test_metadata_and_core_functions() {
    // Test metadata parsing and core function patterns
    let source = r#"
        // Core function with metadata
        add meta {core: true, doc: "Add two numbers"}
        fn (x: Int | Dec, y: Int | Dec): Int | Dec {
            call-lib(::hot::math/add, [x, y])
        }

        // Test function with array metadata
        test_func meta ["test", "unit"]
        fn () { 42 }
        "#;

    let result = parse_hot(source);
    assert!(
        result.is_ok(),
        "Failed to parse metadata and core functions: {:?}",
        result.err()
    );

    let program = result.unwrap();
    // Use the actual default namespace (empty path)
    let default_ns_path = NsPath::new();
    let default_ns = &program.namespaces[&default_ns_path];

    // Check that functions with metadata were parsed
    let add_var = default_ns
        .scope
        .vars
        .iter()
        .find(|(var, _)| var.sym.name() == "add")
        .expect("add function should exist");
    assert!(add_var.0.meta.is_some(), "add should have metadata");

    let test_var = default_ns
        .scope
        .vars
        .iter()
        .find(|(var, _)| var.sym.name() == "test_func")
        .expect("test_func should exist");
    assert!(test_var.0.meta.is_some(), "test_func should have metadata");
}

#[test]
fn test_function_definitions_with_all_flow_types() {
    // Based on bool.hot - test functions with different flow types
    let source = r#"
        // Regular function (no flow type)
        regular_fn fn (x) { x }

        // Serial flow function
        serial_fn fn serial (data) {
            step1 process(data)
            step2 validate(step1)
        }

        // Parallel flow function
        parallel_fn fn parallel (data) {
            branch1 fast_process(data)
            branch2 slow_process(data)
        }

        // Conditional flow function (like in bool.hot)
        if_fn meta {core: true, doc: "Conditional function"}
        fn cond (pred: Any, lazy then: Any): Any {
            pred => { do then }
        }

        // Match flow function (fn match syntax, consistent with fn cond)
        Status enum { Active, Inactive }
        describe_status fn match (s: Status): Str {
            Status.Active => { "active" }
            Status.Inactive => { "inactive" }
        }

        // Match-all flow function
        describe_all fn match-all (s: Status): Map {
            Status.Active => { "is active" }
            Status.Inactive => { "is inactive" }
        }

        // Pipe flow function
        pipe_fn fn (data) {
            data |> clean |> validate |> save
        }
        "#;

    let result = parse_hot(source);
    assert!(
        result.is_ok(),
        "Failed to parse functions with flow types: {:?}",
        result.err()
    );

    let program = result.unwrap();
    // Use the actual default namespace (empty path)
    let default_ns_path = NsPath::new();
    let default_ns = &program.namespaces[&default_ns_path];

    let var_names: Vec<String> = default_ns
        .scope
        .vars
        .keys()
        .map(|var| var.sym.name().to_string())
        .collect();

    // Check all function types were parsed
    assert!(var_names.contains(&"regular_fn".to_string()));
    assert!(var_names.contains(&"serial_fn".to_string()));
    assert!(var_names.contains(&"parallel_fn".to_string()));
    assert!(var_names.contains(&"if_fn".to_string()));
    assert!(var_names.contains(&"pipe_fn".to_string()));
    assert!(var_names.contains(&"Status".to_string())); // enum for match tests
    assert!(var_names.contains(&"describe_status".to_string())); // fn match
    assert!(var_names.contains(&"describe_all".to_string())); // fn match-all

    // Check that if_fn has metadata (like in bool.hot)
    let if_fn_var = default_ns
        .scope
        .vars
        .iter()
        .find(|(var, _)| var.sym.name() == "if_fn")
        .expect("if_fn should exist");
    assert!(if_fn_var.0.meta.is_some(), "if_fn should have metadata");
}

#[test]
fn test_multiple_function_definitions_with_arities_and_types() {
    // Test multiple function definitions with different arities and type annotations
    // This is a key Hot language feature for function overloading
    let source = r#"
        // Function with multiple arities - no types
        add fn
        (x) { x },
        (x, y) { call-lib(::hot::math/add, [x, y]) }

        // Function with type annotations and multiple arities
        convert meta {core: true, doc: "Convert between types"}
        fn
        (value: Str): Int { call-lib(::hot::convert/str-to-int, [value]) },
        (value: Int): Str { call-lib(::hot::convert/int-to-str, [value]) }

        // Function with basic types and no-arg version
        process fn
        (): Null { null },
        (data: Str): Str { call-lib(::hot::process/simple, [data]) }
        "#;

    let result = parse_hot(source);
    assert!(
        result.is_ok(),
        "Failed to parse multiple function definitions: {:?}",
        result.err()
    );

    let program = result.unwrap();
    // Use the actual default namespace (empty path)
    let default_ns_path = NsPath::new();
    let default_ns = &program.namespaces[&default_ns_path];

    let vars: AHashMap<String, &Value> = default_ns
        .scope
        .vars
        .iter()
        .map(|(var, value)| (var.sym.name().to_string(), value))
        .collect();

    // Check add function with multiple arities
    if let Some(Value::Fn(definitions)) = vars.get("add") {
        assert_eq!(
            definitions.len(),
            2,
            "add should have 2 different arity definitions"
        );

        // Check that we have 1-arg and 2-arg versions
        let arities: Vec<usize> = definitions.iter().map(|def| def.args.args.len()).collect();
        assert!(arities.contains(&1), "Should have 1-arg version");
        assert!(arities.contains(&2), "Should have 2-arg version");
    } else {
        panic!("add should be a function with multiple definitions");
    }

    // Check convert function with type annotations and metadata
    if let Some(Value::Fn(definitions)) = vars.get("convert") {
        assert_eq!(
            definitions.len(),
            2,
            "convert should have 2 type-specific definitions"
        );
    } else {
        panic!("convert should be a function with multiple definitions");
    }

    // Check that convert has metadata
    let convert_var = default_ns
        .scope
        .vars
        .iter()
        .find(|(var, _)| var.sym.name() == "convert")
        .expect("convert function should exist");
    assert!(convert_var.0.meta.is_some(), "convert should have metadata");

    // Check process function with basic types
    if let Some(Value::Fn(definitions)) = vars.get("process") {
        assert_eq!(
            definitions.len(),
            2,
            "process should have 2 definitions with different arities"
        );

        // Check for 0-arg and 1-arg versions
        let arities: Vec<usize> = definitions.iter().map(|def| def.args.args.len()).collect();
        assert!(arities.contains(&0), "Should have 0-arg version");
        assert!(arities.contains(&1), "Should have 1-arg version");
    } else {
        panic!("process should be a function with multiple definitions");
    }

    // Verify all functions were parsed
    let var_names: Vec<String> = default_ns
        .scope
        .vars
        .keys()
        .map(|var| var.sym.name().to_string())
        .collect();

    assert!(var_names.contains(&"add".to_string()));
    assert!(var_names.contains(&"convert".to_string()));
    assert!(var_names.contains(&"process".to_string()));
}

#[test]
fn test_variadic_function_parsing() {
    // Test basic variadic function
    let source = r#"
        concat fn (a, b, ...rest) {
            call-lib(::hot::coll/concat, [a, b, ...rest])
        }
        "#;
    let result = parse_hot(source);
    assert!(result.is_ok(), "Should parse variadic function");

    let program = result.unwrap();
    let default_ns_path = NsPath::new();
    let default_ns = &program.namespaces[&default_ns_path];
    let (_, concat_value) = default_ns
        .scope
        .vars
        .iter()
        .find(|(var, _)| var.sym.name() == "concat")
        .expect("concat should exist");

    if let Value::Fn(fn_defs) = concat_value {
        assert_eq!(fn_defs.len(), 1);
        let fn_def = &fn_defs[0];
        assert!(fn_def.args.variadic, "Function should be variadic");
        assert_eq!(fn_def.args.args.len(), 3); // a, b, rest
        assert!(!fn_def.args.args[0].lazy, "First arg should not be lazy");
        assert!(!fn_def.args.args[1].lazy, "Second arg should not be lazy");
        assert!(
            !fn_def.args.args[2].lazy,
            "Variadic arg should not be lazy by default"
        );
    } else {
        panic!("concat should be a function definition");
    }
}

#[test]
fn test_lazy_variadic_function_parsing() {
    // Test lazy variadic function - the new syntax "lazy ...rest"
    let source = r#"
        or fn (a, lazy ...rest) {
            // Short-circuit or with lazy variadic args
            a
        }
        "#;
    let result = parse_hot(source);
    assert!(result.is_ok(), "Should parse lazy variadic function");

    let program = result.unwrap();
    let default_ns_path = NsPath::new();
    let default_ns = &program.namespaces[&default_ns_path];
    let (_, or_value) = default_ns
        .scope
        .vars
        .iter()
        .find(|(var, _)| var.sym.name() == "or")
        .expect("or should exist");

    if let Value::Fn(fn_defs) = or_value {
        assert_eq!(fn_defs.len(), 1);
        let fn_def = &fn_defs[0];
        assert!(fn_def.args.variadic, "Function should be variadic");
        assert_eq!(fn_def.args.args.len(), 2); // a, rest
        assert!(!fn_def.args.args[0].lazy, "First arg should not be lazy");
        assert!(fn_def.args.args[1].lazy, "Variadic arg should be lazy");
    } else {
        panic!("or should be a function definition");
    }
}

#[test]
fn test_lazy_variadic_with_type_annotation() {
    // Test lazy variadic with type annotation
    let source = r#"
        and fn (a: Any, lazy ...rest: Any): Any {
            a
        }
        "#;
    let result = parse_hot(source);
    assert!(
        result.is_ok(),
        "Should parse lazy variadic with type annotation"
    );

    let program = result.unwrap();
    let default_ns_path = NsPath::new();
    let default_ns = &program.namespaces[&default_ns_path];
    let (_, and_value) = default_ns
        .scope
        .vars
        .iter()
        .find(|(var, _)| var.sym.name() == "and")
        .expect("and should exist");

    if let Value::Fn(fn_defs) = and_value {
        assert_eq!(fn_defs.len(), 1);
        let fn_def = &fn_defs[0];
        assert!(fn_def.args.variadic, "Function should be variadic");
        assert!(fn_def.args.args[1].lazy, "Variadic arg should be lazy");
        assert!(
            fn_def.args.args[1].type_annotation.is_some(),
            "Variadic arg should have type annotation"
        );
    } else {
        panic!("and should be a function definition");
    }
}

#[test]
fn test_lazy_variadic_in_cond_flow() {
    // Test lazy variadic in cond flow type function
    let source = r#"
        or fn
        cond (a: Any, lazy ...rest: Any): Any {
            is-truthy(a) => { a }
            => { first(rest) }
        }
        "#;
    let result = parse_hot(source);
    assert!(result.is_ok(), "Should parse lazy variadic in cond flow");

    let program = result.unwrap();
    let default_ns_path = NsPath::new();
    let default_ns = &program.namespaces[&default_ns_path];
    let (_, or_value) = default_ns
        .scope
        .vars
        .iter()
        .find(|(var, _)| var.sym.name() == "or")
        .expect("or should exist");

    if let Value::Fn(fn_defs) = or_value {
        let fn_def = &fn_defs[0];
        assert!(fn_def.args.variadic, "Function should be variadic");
        assert!(fn_def.args.args[1].lazy, "Variadic arg should be lazy");
    } else {
        panic!("or should be a function definition");
    }
}

// ============================================================================
// Namespace Aliasing Tests
// ============================================================================

#[test]
fn test_namespace_alias_simple() {
    // Test basic namespace alias syntax: ::alias ::source::path
    let source = r#"
::test::ns ns

::http ::hot::http

x 42
        "#;
    let result = parse_hot(source);
    assert!(
        result.is_ok(),
        "Should parse simple namespace alias: {:?}",
        result.err()
    );

    let program = result.unwrap();
    let ns_path = NsPath::from("::test::ns");
    let ns = program
        .namespaces
        .get(&ns_path)
        .expect("Namespace should exist");

    // Check that the alias was captured
    assert!(
        ns.aliases.contains_key(&NsPath::from("::http")),
        "Alias ::http should exist in namespace aliases"
    );
    assert_eq!(
        ns.aliases.get(&NsPath::from("::http")),
        Some(&NsPath::from("::hot::http")),
        "::http should map to ::hot::http"
    );
}

#[test]
fn test_namespace_alias_multiple() {
    // Test multiple namespace aliases in same namespace
    let source = r#"
::test::ns ns

::http ::hot::http
::env ::hot::env
::ctx ::hot::ctx

x 42
        "#;
    let result = parse_hot(source);
    assert!(
        result.is_ok(),
        "Should parse multiple namespace aliases: {:?}",
        result.err()
    );

    let program = result.unwrap();
    let ns_path = NsPath::from("::test::ns");
    let ns = program
        .namespaces
        .get(&ns_path)
        .expect("Namespace should exist");

    // Check all aliases
    assert_eq!(ns.aliases.len(), 3, "Should have 3 aliases");
    assert_eq!(
        ns.aliases.get(&NsPath::from("::http")),
        Some(&NsPath::from("::hot::http"))
    );
    assert_eq!(
        ns.aliases.get(&NsPath::from("::env")),
        Some(&NsPath::from("::hot::env"))
    );
    assert_eq!(
        ns.aliases.get(&NsPath::from("::ctx")),
        Some(&NsPath::from("::hot::ctx"))
    );
}

#[test]
fn test_namespace_alias_with_deeper_path() {
    // Test alias to deeply nested namespace
    let source = r#"
::test::ns ns

::time ::hot::time
::str ::hot::str

x 42
        "#;
    let result = parse_hot(source);
    assert!(
        result.is_ok(),
        "Should parse aliases to deeper paths: {:?}",
        result.err()
    );

    let program = result.unwrap();
    let ns_path = NsPath::from("::test::ns");
    let ns = program
        .namespaces
        .get(&ns_path)
        .expect("Namespace should exist");

    assert_eq!(
        ns.aliases.get(&NsPath::from("::time")),
        Some(&NsPath::from("::hot::time"))
    );
    assert_eq!(
        ns.aliases.get(&NsPath::from("::str")),
        Some(&NsPath::from("::hot::str"))
    );
}

#[test]
fn test_namespace_alias_in_default_namespace() {
    // Test alias in default (unnamed) namespace
    let source = r#"
::env ::hot::env

config ::env/get("CONFIG", "default")
        "#;
    let result = parse_hot(source);
    assert!(
        result.is_ok(),
        "Should parse alias in default namespace: {:?}",
        result.err()
    );

    let program = result.unwrap();
    let default_ns_path = NsPath::new();
    let ns = program
        .namespaces
        .get(&default_ns_path)
        .expect("Default namespace should exist");

    assert_eq!(
        ns.aliases.get(&NsPath::from("::env")),
        Some(&NsPath::from("::hot::env"))
    );
}

#[test]
fn test_namespace_alias_with_function_call() {
    // Test that aliases work alongside function calls
    let source = r#"
::test::ns ns

::http ::hot::http

// This should parse correctly with the alias declared
result ::http/get("https://example.com")
        "#;
    let result = parse_hot(source);
    assert!(
        result.is_ok(),
        "Should parse alias with function call usage: {:?}",
        result.err()
    );

    let program = result.unwrap();
    let ns_path = NsPath::from("::test::ns");
    let ns = program
        .namespaces
        .get(&ns_path)
        .expect("Namespace should exist");

    assert!(
        ns.aliases.contains_key(&NsPath::from("::http")),
        "::http alias should be present"
    );
}

#[test]
fn test_namespace_alias_not_confused_with_ns_ref() {
    // Test that regular namespace references are not confused with alias definitions
    let source = r#"
::test::ns ns

// This is a function alias (variable assignment)
get-env ::hot::env/get

// This is a namespace alias (starts with ::, followed by another :: namespace)
::env ::hot::env

x 42
        "#;
    let result = parse_hot(source);
    assert!(
        result.is_ok(),
        "Should distinguish ns alias from function alias: {:?}",
        result.err()
    );

    let program = result.unwrap();
    let ns_path = NsPath::from("::test::ns");
    let ns = program
        .namespaces
        .get(&ns_path)
        .expect("Namespace should exist");

    // Should have the namespace alias
    assert_eq!(
        ns.aliases.get(&NsPath::from("::env")),
        Some(&NsPath::from("::hot::env"))
    );

    // Should also have the function alias as a variable
    let has_get_env = ns
        .scope
        .vars
        .iter()
        .any(|(var, _)| var.sym.name() == "get-env");
    assert!(
        has_get_env,
        "get-env function alias should exist as variable"
    );
}

#[test]
fn test_namespace_alias_with_multi_segment_alias() {
    // Test alias that has multiple segments
    let source = r#"
::test::ns ns

::my::http ::hot::http

x 42
        "#;
    let result = parse_hot(source);
    assert!(
        result.is_ok(),
        "Should parse multi-segment alias: {:?}",
        result.err()
    );

    let program = result.unwrap();
    let ns_path = NsPath::from("::test::ns");
    let ns = program
        .namespaces
        .get(&ns_path)
        .expect("Namespace should exist");

    assert_eq!(
        ns.aliases.get(&NsPath::from("::my::http")),
        Some(&NsPath::from("::hot::http"))
    );
}

#[test]
fn test_namespace_alias_in_function_body() {
    let source = r#"
::test::ns ns

my-fn fn () {
  ::env ::hot::env
  result ::env/get("HOME", "/default")
  result
}
        "#;
    let result = parse_hot(source);
    assert!(
        result.is_ok(),
        "Should parse namespace alias inside function body: {:?}",
        result.err()
    );

    let program = result.unwrap();
    let ns_path = NsPath::from("::test::ns");
    let ns = program
        .namespaces
        .get(&ns_path)
        .expect("Namespace should exist");

    // The alias should NOT be on the namespace (it's scoped to the function)
    assert!(
        !ns.aliases.contains_key(&NsPath::from("::env")),
        "Alias ::env should NOT be on the namespace (it's flow-scoped)"
    );

    // The alias should be on the function body's flow
    let (_, fn_value) = ns
        .scope
        .vars
        .iter()
        .find(|(var, _)| var.sym.name() == "my-fn")
        .expect("my-fn should exist");
    if let Value::Fn(fn_defs) = fn_value {
        if let Value::Flow(flow) = &fn_defs[0].body {
            assert_eq!(flow.aliases.len(), 1, "Flow should have 1 alias");
            assert_eq!(flow.aliases[0].1, NsPath::from("::env"));
            assert_eq!(flow.aliases[0].2, NsPath::from("::hot::env"));
        } else {
            panic!("Function body should be a Flow");
        }
    } else {
        panic!("my-fn should be a function");
    }
}

#[test]
fn test_variant_union_type() {
    let source = r#"
::test::ns ns

Direction type
  | Up
  | Down
  | Left
  | Right
        "#;
    let result = parse_hot(source);
    assert!(
        result.is_ok(),
        "Should parse variant union type: {:?}",
        result.err()
    );

    let program = result.unwrap();
    let ns_path = NsPath::from("::test::ns");
    let ns = program
        .namespaces
        .get(&ns_path)
        .expect("Namespace should exist");

    // Should have the Direction type
    let has_direction = ns
        .scope
        .vars
        .iter()
        .any(|(var, _)| var.sym.name() == "Direction");
    assert!(has_direction, "Direction type should exist as variable");

    // Find the Direction type and check its variants
    let direction_var = ns
        .scope
        .vars
        .iter()
        .find(|(var, _)| var.sym.name() == "Direction");
    if let Some((_, value)) = direction_var {
        if let Value::TypeDef(type_def) = value {
            assert!(
                type_def.variants.is_some(),
                "Direction should have variants: {:?}",
                type_def
            );
            let variants = type_def.variants.as_ref().unwrap();
            assert_eq!(variants.len(), 4, "Should have 4 variants");
            assert_eq!(variants[0].name.name(), "Up");
            assert_eq!(variants[1].name.name(), "Down");
            assert_eq!(variants[2].name.name(), "Left");
            assert_eq!(variants[3].name.name(), "Right");
        } else {
            panic!("Direction should be a TypeDef, got: {:?}", value);
        }
    }
}

#[test]
fn test_variant_union_type_with_type_ref() {
    let source = r#"
::test::ns ns

Circle type { radius: Dec }

Shape type
  | Circle(Circle)
  | Point
        "#;
    let result = parse_hot(source);
    assert!(
        result.is_ok(),
        "Should parse variant union type with type ref: {:?}",
        result.err()
    );

    let program = result.unwrap();
    let ns_path = NsPath::from("::test::ns");
    let ns = program
        .namespaces
        .get(&ns_path)
        .expect("Namespace should exist");

    // Find the Shape type
    let shape_var = ns
        .scope
        .vars
        .iter()
        .find(|(var, _)| var.sym.name() == "Shape");
    if let Some((_, value)) = shape_var {
        if let Value::TypeDef(type_def) = value {
            assert!(
                type_def.variants.is_some(),
                "Shape should have variants: {:?}",
                type_def
            );
            let variants = type_def.variants.as_ref().unwrap();
            assert_eq!(variants.len(), 2, "Should have 2 variants");
            assert_eq!(variants[0].name.name(), "Circle");
            assert_eq!(variants[0].type_ref, Some("Circle".to_string()));
            assert_eq!(variants[1].name.name(), "Point");
            assert_eq!(variants[1].type_ref, None); // Unit variant
        } else {
            panic!("Shape should be a TypeDef, got: {:?}", value);
        }
    }
}

/// Helpers shared by the open-enum / arrow-enrollment parser tests.
fn find_type_def<'a>(program: &'a Program, name: &str) -> Option<&'a TypeDef> {
    for ns in program.namespaces.values() {
        for (var, value) in &ns.scope.vars {
            if var.sym.name() == name
                && let Value::TypeDef(td) = value
            {
                return Some(td);
            }
        }
    }
    None
}

fn find_type_implementations<'a>(
    program: &'a Program,
    source: &str,
    target: &str,
) -> Vec<&'a TypeImplementation> {
    let mut out = Vec::new();
    for ns in program.namespaces.values() {
        for (_var, value) in &ns.scope.vars {
            if let Value::TypeImplementation(ti) = value
                && ti.source_type == source
                && ti.target_type == target
            {
                out.push(ti.as_ref());
            }
        }
    }
    out
}

#[test]
fn test_parse_enum_open_marks_is_open() {
    let source = r#"
::test::ns ns

Shape enum open { Circle(Circle), Rectangle(Rectangle) }
        "#;
    let program = parse_hot(source).expect("should parse open enum");
    let td = find_type_def(&program, "Shape").expect("Shape TypeDef should exist");
    assert!(td.is_open, "open enum should set is_open = true");
    let variants = td.variants.as_ref().expect("should have variants");
    assert_eq!(variants.len(), 2);
    assert_eq!(variants[0].name.name(), "Circle");
    assert_eq!(variants[1].name.name(), "Rectangle");
}

#[test]
fn test_parse_enum_open_empty_body_is_allowed() {
    // An open enum with no seed variants is meaningful — it's a pure
    // extension point that gets populated later via `Source -> Enum.X`.
    let source = r#"
::test::ns ns

Event enum open {}
        "#;
    let program = parse_hot(source).expect("should parse empty open enum");
    let td = find_type_def(&program, "Event").expect("Event TypeDef should exist");
    assert!(td.is_open);
    assert_eq!(
        td.variants.as_ref().map(|v| v.len()).unwrap_or(0),
        0,
        "empty open enum should have zero seed variants"
    );
}

#[test]
fn test_parse_closed_enum_is_not_open() {
    let source = r#"
::test::ns ns

Direction enum { Up, Down, Left, Right }
        "#;
    let program = parse_hot(source).expect("should parse closed enum");
    let td = find_type_def(&program, "Direction").expect("Direction TypeDef");
    assert!(!td.is_open, "closed enum must have is_open = false");
    assert_eq!(td.variants.as_ref().map(|v| v.len()), Some(4));
}

#[test]
fn test_parse_arrow_dotted_target() {
    // Bodyless dotted-target arrow exercises the parser path most
    // directly without depending on whether the rest of the function
    // grammar (return-type annotations on dotted targets, body parsing
    // of `Shape.Tri(t)`) has been updated. The bodyless form shows
    // that the *target* parser accepts the dotted name and produces a
    // registered implementation under the dotted key.
    let source = r#"
::test::ns ns

Shape enum open { Circle(Circle) }
Triangle type { base: Dec, height: Dec }
Triangle -> Shape.Tri
        "#;
    let program = parse_hot(source).expect("should parse dotted-target arrow");
    let impls = find_type_implementations(&program, "Triangle", "Shape.Tri");
    assert_eq!(
        impls.len(),
        1,
        "should register one Triangle -> Shape.Tri implementation"
    );
}

#[test]
fn test_parse_bodyless_arrow_synthesizes_wrap() {
    let source = r#"
::test::ns ns

Shape enum open { Circle(Circle) }
Triangle type { base: Dec, height: Dec }
Triangle -> Shape.Tri
        "#;
    let program = parse_hot(source).expect("should parse bodyless arrow");
    let impls = find_type_implementations(&program, "Triangle", "Shape.Tri");
    assert_eq!(impls.len(), 1, "bodyless arrow should produce one impl");
    let impl_value = &impls[0].implementation;
    // The synthesized implementation should be a Value::Fn with one
    // FnDef whose return type matches the dotted target.
    match impl_value {
        Value::Fn(defs) => {
            assert_eq!(defs.len(), 1, "synthesized fn has exactly one arity");
            let def = &defs[0];
            assert_eq!(def.return_type.as_deref(), Some("Shape.Tri"));
            assert_eq!(def.args.args.len(), 1);
            assert_eq!(
                def.args.args[0].type_annotation.as_deref(),
                Some("Triangle")
            );
        }
        other => panic!("expected Value::Fn for synthesized wrap, got {:?}", other),
    }
}

#[test]
fn test_parse_bodyless_arrow_namespaced_target() {
    let source = r#"
::test::ns ns

Triangle type { base: Dec, height: Dec }
Triangle -> ::other/Shape.Tri
        "#;
    let program = parse_hot(source).expect("should parse namespaced bodyless arrow");
    let impls = find_type_implementations(&program, "Triangle", "::other/Shape.Tri");
    assert_eq!(
        impls.len(),
        1,
        "should accept namespaced dotted bodyless target"
    );
}

#[test]
fn test_parse_open_literal_union_marks_is_open() {
    let source = r#"
::test::ns ns

Fruit type open "apple" | "banana" | "orange"
        "#;
    let program = parse_hot(source).expect("should parse open literal union");
    let td = find_type_def(&program, "Fruit").expect("Fruit TypeDef should exist");
    assert!(td.is_open, "open literal union should set is_open = true");
    let alias = td.type_alias.as_ref().expect("should have type alias");
    match alias {
        crate::lang::ast::TypeExpr::Union(members) => {
            assert_eq!(members.len(), 3);
        }
        other => panic!("expected Union, got {:?}", other),
    }
}

#[test]
fn test_parse_open_literal_union_with_leading_pipe() {
    let source = r#"
::test::ns ns

Fruit type open | "kiwi"
        "#;
    let program = parse_hot(source).expect("should parse open literal union with leading |");
    let td = find_type_def(&program, "Fruit").expect("Fruit TypeDef should exist");
    assert!(
        td.is_open,
        "open literal union with leading | should set is_open = true"
    );
    let alias = td.type_alias.as_ref().expect("should have type alias");
    // Single-member alias is not wrapped in Union — `is_open` is the
    // discriminator.
    match alias {
        crate::lang::ast::TypeExpr::Literal(crate::lang::ast::LiteralType::Str(s)) => {
            assert_eq!(s, "kiwi")
        }
        other => panic!("expected Literal Str(\"kiwi\"), got {:?}", other),
    }
}

#[test]
fn test_parse_open_literal_union_with_leading_pipe_multi() {
    let source = r#"
::test::ns ns

Fruit type open | "kiwi" | "mango"
        "#;
    let program = parse_hot(source).expect("should parse open literal union with leading |");
    let td = find_type_def(&program, "Fruit").expect("Fruit TypeDef should exist");
    assert!(td.is_open);
    match td.type_alias.as_ref().expect("alias") {
        crate::lang::ast::TypeExpr::Union(members) => assert_eq!(members.len(), 2),
        other => panic!("expected Union, got {:?}", other),
    }
}

#[test]
fn test_parse_closed_literal_union_is_not_open() {
    let source = r#"
::test::ns ns

Fruit type "apple" | "banana"
        "#;
    let program = parse_hot(source).expect("should parse closed literal union");
    let td = find_type_def(&program, "Fruit").expect("Fruit TypeDef should exist");
    assert!(
        !td.is_open,
        "closed literal union must keep is_open = false"
    );
}

#[test]
fn test_parse_open_keyword_not_consumed_when_no_literal_follows() {
    // `Foo type open` (with nothing or a non-literal after `open`) is
    // not a valid open-literal-union declaration. The parser must NOT
    // greedily consume `open` here — instead it falls through to the
    // existing identifier-alias path so `open` is treated as a regular
    // (unknown) type name. The type checker handles the diagnostic.
    let source = r#"
::test::ns ns

Foo type open
        "#;
    let program = parse_hot(source).expect("should parse without panicking");
    let td = find_type_def(&program, "Foo").expect("Foo TypeDef should exist");
    assert!(
        !td.is_open,
        "bare `type open` (no literals/leading pipe) must not set is_open"
    );
}

#[test]
fn test_parse_open_literal_union_with_int_members() {
    let source = r#"
::test::ns ns

Roll type open 1 | 2 | 3
        "#;
    let program = parse_hot(source).expect("should parse open literal union of ints");
    let td = find_type_def(&program, "Roll").expect("Roll TypeDef should exist");
    assert!(td.is_open);
    match td.type_alias.as_ref().expect("alias") {
        crate::lang::ast::TypeExpr::Union(members) => assert_eq!(members.len(), 3),
        other => panic!("expected Union of ints, got {:?}", other),
    }
}

#[test]
fn test_spaced_paren_in_a_flow_branch_binds_a_lambda() {
    // `name (…)` with a space binds the parenthesized value in a flow branch,
    // as in a function body; `name(…)` stays a call.
    let source = "g fn cond (n: Int): Int {\n    lte(n, 1) => { n }\n    => {\n        h (x) { add(x, 1) }\n        h(n)\n    }\n}";
    let program = parse_hot(source).expect("parses");
    let default_ns = &program.namespaces[&NsPath::new()];
    let body = default_ns
        .scope
        .vars
        .iter()
        .find_map(|(var, value)| match value {
            Value::Fn(defs) if var.sym.name() == "g" => Some(&defs[0].body),
            _ => None,
        })
        .expect("g is a function");
    let Value::Flow(cond) = body else {
        panic!("expected a cond body, got {:?}", body)
    };
    let branch = match cond.expressions.last() {
        Some(Value::Cond(_, _, flow)) | Some(Value::CondDefault(flow)) => flow,
        other => panic!("expected the default branch, got {:?}", other),
    };
    let Some(Value::Flow(block)) = branch.expressions.first() else {
        panic!("expected the branch's block, got {:?}", branch.expressions)
    };
    assert!(
        matches!(&block.expressions[0], Value::Ref(Ref::Var(v)) if v.var.sym.name() == "h"),
        "h should be bound, got {:?}",
        block.expressions
    );
    assert!(
        matches!(&block.expressions[1], Value::Lambda(_)),
        "h should be bound to a lambda, got {:?}",
        block.expressions[1]
    );
    assert!(
        matches!(&block.expressions[2], Value::FnCall(_)),
        "h(n) is a call"
    );
}

#[test]
fn test_spaced_paren_in_a_flow_body_binds_a_lambda() {
    // Serial and parallel flow bodies bind `name (…)` too.
    for flow_type in ["serial", "parallel"] {
        let source = format!("v {flow_type} {{\n    h (x) {{ add(x, 1) }}\n    k(2)\n}}");
        let program = parse_hot(&source).expect("parses");
        let default_ns = &program.namespaces[&NsPath::new()];
        let flow = default_ns
            .scope
            .vars
            .iter()
            .find_map(|(var, value)| match value {
                Value::Flow(flow) if var.sym.name() == "v" => Some(flow),
                _ => None,
            })
            .expect("v is a flow");
        assert!(
            matches!(&flow.expressions[0], Value::Ref(Ref::Var(v)) if v.var.sym.name() == "h"),
            "{flow_type}: h should be bound, got {:?}",
            flow.expressions
        );
        assert!(
            matches!(&flow.expressions[1], Value::Lambda(_)),
            "{flow_type}: h should be bound to a lambda, got {:?}",
            flow.expressions[1]
        );
        assert!(
            matches!(&flow.expressions[2], Value::FnCall(_)),
            "{flow_type}: k(2) is a call, got {:?}",
            flow.expressions
        );
    }

    // So do `fn serial` and `fn parallel` bodies, which name each bare
    // expression's value.
    for flow_type in ["serial", "parallel"] {
        let source = format!("g fn {flow_type} () {{\n    h (x) {{ add(x, 1) }}\n    k(2)\n}}");
        let program = parse_hot(&source).expect("parses");
        let default_ns = &program.namespaces[&NsPath::new()];
        let body = default_ns
            .scope
            .vars
            .iter()
            .find_map(|(var, value)| match value {
                Value::Fn(defs) if var.sym.name() == "g" => Some(&defs[0].body),
                _ => None,
            })
            .expect("g is a function");
        let Value::Flow(flow) = body else {
            panic!("{flow_type}: expected a flow body, got {:?}", body)
        };
        assert!(
            matches!(&flow.expressions[0], Value::Ref(Ref::Var(v)) if v.var.sym.name() == "h"),
            "fn {flow_type}: h should be bound, got {:?}",
            flow.expressions
        );
        assert!(
            matches!(&flow.expressions[1], Value::Lambda(_)),
            "fn {flow_type}: h should be bound to a lambda, got {:?}",
            flow.expressions[1]
        );
        assert!(
            matches!(&flow.expressions[3], Value::FnCall(_)),
            "fn {flow_type}: k(2) is a call, got {:?}",
            flow.expressions
        );
    }
}

/// A `where` declares hidden helpers before the declaration it belongs to,
/// so a file's last value is never one of them, even when the clause is on
/// the line after the closing brace.
#[test]
fn where_helpers_precede_their_declaration() {
    for source in [
        "::t ns\n\nServer type {\n    port: Int\n}\nwhere gt(%.port, 0)\n",
        "::t ns\n\nServer type {\n    port: Int\n} where gt(%.port, 0)\n",
        "::t ns\n\nn: Int 3\nwhere gt(%, 0)\n",
        "::t ns\n\nf fn (n: Int where gt(%, 0)): Int { n }\n",
    ] {
        let program = parse_hot_file(source, "t.hot").unwrap();
        let namespace = program
            .namespaces
            .values()
            .find(|ns| ns.path.to_string() == "::t")
            .unwrap();
        let names: Vec<&str> = namespace.scope.vars.keys().map(|v| v.sym.name()).collect();
        let last = *names.last().unwrap();
        assert!(
            !crate::lang::ast::is_where_predicate(last)
                && !crate::lang::ast::is_inline_refinement_type(last),
            "{source:?} ends with {last}: {names:?}"
        );
    }
}

/// An inline `where` in an enum payload declares a hidden refinement type,
/// as it does for a field, in the brace and the `|` forms.
#[test]
fn enum_payloads_take_an_inline_where() {
    for source in [
        "::t ns\n\nDue enum { Hours(Int where gt(%, 0)), Done }\n",
        "::t ns\n\nDue type\n  | Hours(Int where gt(%, 0))\n  | Done\n",
    ] {
        let program = parse_hot_file(source, "t.hot").unwrap_or_else(|e| panic!("{source:?}: {e}"));
        let namespace = program
            .namespaces
            .values()
            .find(|ns| ns.path.to_string() == "::t")
            .unwrap();
        let variants = namespace
            .scope
            .vars
            .iter()
            .find_map(|(var, value)| match value {
                Value::TypeDef(def) if var.sym.name() == "Due" => def.variants.clone(),
                _ => None,
            })
            .unwrap_or_else(|| panic!("{source:?}: no Due variants"));
        let payload = variants[0].type_ref.as_deref().unwrap_or_default();
        assert!(
            crate::lang::ast::is_inline_refinement_type(payload),
            "{source:?}: Hours carries {payload:?}"
        );
        assert!(
            namespace
                .scope
                .vars
                .keys()
                .any(|var| var.sym.name() == payload),
            "{source:?}: {payload} is not declared"
        );
    }
}

/// `name: value` in a call is a named argument. The name can be any
/// identifier or keyword, `lazy` included, and the call prints back the way
/// it was written.
#[test]
fn named_arguments_parse_in_calls() {
    for source in [
        "User(name: \"Ada\", lazy: true, type: \"admin\")",
        "Shape.Circle(radius: 2.5)",
        "::geo/Circle(radius: 2.5)",
        "User(\n    name: \"Ada\",\n    email:\n        \"ada@example.com\",\n)",
    ] {
        let value = parse_hot_expression(source).unwrap_or_else(|e| panic!("{source:?}: {e}"));
        let Value::FnCall(call) = value else {
            panic!("{source:?} is not a call");
        };
        assert!(
            call.args.iter().all(|arg| arg.name.is_some() && !arg.lazy),
            "{source:?}: {:?}",
            call.args
        );
    }
    let value = parse_hot_expression("User(age: 3, lazy: true)").unwrap();
    assert_eq!(value.to_string(), "User(age: 3, lazy: true)");
}

/// `::ns/Type.Variant` is a qualified reference whose name is
/// `Type.Variant`, the name the variant's constructor is registered under,
/// whether it is called or not.
#[test]
fn qualified_enum_variants_parse_as_qualified_references() {
    fn variant_name(value: &Value) -> Option<(String, String)> {
        match value {
            Value::Ref(Ref::Ns(ns_ref)) => {
                Some((ns_ref.ns.to_string(), ns_ref.function_name.clone()?))
            }
            Value::FnCall(call) => variant_name(&call.function),
            _ => None,
        }
    }
    for (source, ns, name) in [
        ("::geo/Shape.Circle(radius: 2.5)", "::geo", "Shape.Circle"),
        ("::g/Shape.Circle({radius: 2.5})", "::g", "Shape.Circle"),
        ("::geo::shapes/Shape.Dot", "::geo::shapes", "Shape.Dot"),
        ("::hot::type/Result.Ok(1)", "::hot::type", "Result.Ok"),
    ] {
        let value = parse_hot_expression(source).unwrap_or_else(|e| panic!("{source:?}: {e}"));
        assert_eq!(
            variant_name(&value),
            Some((ns.to_string(), name.to_string())),
            "{source:?}: {value:?}"
        );
    }
    let err = format!(
        "{:?}",
        parse_hot_expression("::geo/Shape.").expect_err("no variant")
    );
    assert!(err.contains("Expected identifier"), "{err}");
}

/// A variant's payload type can be qualified, in both enum forms.
#[test]
fn enum_variant_payload_types_can_be_qualified() {
    let source = r#"::forms ns
::gt ::geo::types
Form enum { Ring(::geo::types/Round), Disk(::gt/Round), Square(Square), Dot }
Path type
  | Bend(::geo::types/Round)
  | Flat
"#;
    let program = parse_hot(source).unwrap_or_else(|e| panic!("{e}"));
    let payloads = |name: &str| -> Vec<Option<String>> {
        find_type_def(&program, name)
            .and_then(|def| def.variants.as_ref())
            .unwrap_or_else(|| panic!("{name} has no variants"))
            .iter()
            .map(|variant| variant.type_ref.clone())
            .collect()
    };
    assert_eq!(
        payloads("Form"),
        vec![
            Some("::geo::types/Round".to_string()),
            Some("::gt/Round".to_string()),
            Some("Square".to_string()),
            None,
        ]
    );
    assert_eq!(
        payloads("Path"),
        vec![Some("::geo::types/Round".to_string()), None]
    );
}

/// A variant's payload type can be any type expression, in both enum forms.
#[test]
fn enum_variant_payload_types_can_be_type_expressions() {
    let source = r#"::forms ns
Status enum { Many(Vec<Ask>), Counts(Map<Str, Int>), Maybe(Ask?), Either(Ask | ::geo/Round), One(Ask), Done }
Steps type
  | Each(Vec<::geo/Round>)
  | Stop
"#;
    let program = parse_hot(source).unwrap_or_else(|e| panic!("{e}"));
    let payloads = |name: &str| -> Vec<Option<String>> {
        find_type_def(&program, name)
            .and_then(|def| def.variants.as_ref())
            .unwrap_or_else(|| panic!("{name} has no variants"))
            .iter()
            .map(|variant| variant.type_ref.clone())
            .collect()
    };
    assert_eq!(
        payloads("Status"),
        vec![
            Some("Vec<Ask>".to_string()),
            Some("Map<Str, Int>".to_string()),
            Some("Ask?".to_string()),
            Some("Ask | ::geo/Round".to_string()),
            Some("Ask".to_string()),
            None,
        ]
    );
    assert_eq!(
        payloads("Steps"),
        vec![Some("Vec<::geo/Round>".to_string()), None]
    );

    let err = format!(
        "{:?}",
        parse_hot("::forms ns\nStatus enum { Many(Vec<Ask> Extra) }\n").expect_err("unclosed")
    );
    assert!(
        err.contains("Expected ')' after variant type reference"),
        "{err}"
    );
}

#[test]
fn named_arguments_come_last_and_once() {
    for (source, message) in [
        (
            "User(name: \"Ada\", \"x\")",
            "A positional argument can't follow a named argument",
        ),
        ("User(name: \"Ada\", name: \"Bo\")", "`name` is named twice"),
        (
            "f(a: 1, lazy: 2, b)",
            "A positional argument can't follow a named argument",
        ),
    ] {
        let err = format!("{:?}", parse_hot_expression(source).expect_err(source));
        assert!(err.contains(message), "{source:?}: {err}");
    }
}

/// At namespace level, `m.log("x")` calls the field, as it does in a
/// function body. A value after the path deep-assigns, a space before `(`
/// never calls, and a path alone on its line reads it without taking the
/// next line as its value.
#[test]
fn top_level_dotted_path_calls_reads_and_assigns() {
    let source = "m.log(\"call\")\nw.inner.log(\"nested\")\nhs[0].log(\"indexed\")\nm.log \"assigned\"\nm.log (\"spaced\")\nm.log  // a read\nz 9\n";
    let program = parse_hot(source).expect("parses");
    let vars: Vec<(&Var, &Value)> = program.namespaces[&NsPath::new()]
        .scope
        .vars
        .iter()
        .collect();
    assert_eq!(vars.len(), 7, "{vars:#?}");

    for (var, value) in &vars[..3] {
        assert!(var.sym.name().starts_with("$var_"), "{var:?}");
        assert!(var.deep_set.is_none(), "{var:?}");
        assert!(matches!(value, Value::FnCall(_)), "{value:?}");
    }
    for (var, value) in &vars[3..5] {
        assert_eq!(var.sym.name(), "m");
        assert_eq!(var.deep_set, Some(DeepPath::Key("log".to_string())));
        assert!(matches!(value, Value::Val(Val::Str(_), _)), "{value:?}");
    }
    let (read, value) = vars[5];
    assert!(read.sym.name().starts_with("$var_"), "{read:?}");
    assert!(
        matches!(value, Value::Ref(Ref::Var(var_ref))
            if var_ref.var.deep_path == Some(DeepPath::Key("log".to_string()))),
        "{value:?}"
    );
    assert_eq!(vars[6].0.sym.name(), "z");

    // Configuration-style deep paths still assign.
    let program = parse_hot("hot.set.project \"p\"\nhot.remote.dev.url ::env/get(\"URL\", \"\")\n")
        .expect("parses");
    let names: Vec<_> = program.namespaces[&NsPath::new()]
        .scope
        .vars
        .keys()
        .map(|var| (var.sym.name().to_string(), var.deep_set.is_some()))
        .collect();
    assert_eq!(
        names,
        vec![("hot".to_string(), true), ("hot".to_string(), true)]
    );
}

fn nested_calls(levels: usize) -> String {
    format!("x {}1{}", "add(1, ".repeat(levels), ")".repeat(levels))
}

/// Runs `body` on a thread with the stack the `hot` CLI gives the threads it
/// parses on (`main_with_providers`). A test thread's default 2 MB is less
/// than the parser needs at `MAX_NESTING_DEPTH`, by a margin that depends on
/// the platform and the build.
fn on_a_parsing_stack(body: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn(body)
        .expect("spawn")
        .join()
        .expect("the parsing thread panicked");
}

/// Nesting past `MAX_NESTING_DEPTH` fails with an error at the expression
/// that goes too deep, rather than overflowing the stack.
#[test]
fn nesting_past_the_limit_is_a_located_parse_error() {
    on_a_parsing_stack(nesting_past_the_limit_fails);
}

fn nesting_past_the_limit_fails() {
    // The innermost `1` is one level below the last call.
    assert!(parse_hot(&nested_calls(MAX_NESTING_DEPTH - 1)).is_ok());

    let error = parse_hot(&nested_calls(MAX_NESTING_DEPTH)).expect_err("too deep");
    assert!(error.message.contains("Nesting is too deep"), "{error}");
    // The first argument of the last call is the level too many.
    let column = "x ".len() + "add(1, ".len() * (MAX_NESTING_DEPTH - 1) + "add(".len() + 1;
    assert_eq!(
        (error.location.line, error.location.column),
        (1, column),
        "{error}"
    );

    // Far deeper input fails the same way instead of overflowing.
    for source in [
        nested_calls(5000),
        format!("x {}1{}", "[".repeat(5000), "]".repeat(5000)),
        format!("x {}1{}", "(".repeat(5000), ")".repeat(5000)),
        format!(
            "x {}1{}",
            "cond { true => { ".repeat(5000),
            " } }".repeat(5000)
        ),
        format!("x {}1{}", "(a) { ".repeat(5000), " }".repeat(5000)),
        format!("x: {}Int{} 1", "Vec<".repeat(5000), ">".repeat(5000)),
    ] {
        let error = parse_hot(&source).expect_err("too deep");
        assert!(error.message.contains("Nesting is too deep"), "{error}");
    }
}

/// A template's expressions nest inside the template, so they count
/// toward the limit too.
#[test]
fn nesting_continues_into_template_expressions() {
    on_a_parsing_stack(nesting_continues_into_templates);
}

fn nesting_continues_into_templates() {
    let half = MAX_NESTING_DEPTH / 2;
    let source = format!(
        "x {}`${{{}1{}}}`{}",
        "add(1, ".repeat(half),
        "add(1, ".repeat(half),
        ")".repeat(half),
        ")".repeat(half)
    );
    let error = parse_hot(&source).expect_err("too deep");
    assert!(error.message.contains("Nesting is too deep"), "{error}");
}

/// `::ns/items[1]` would drop the index and `::ns/config.db.host` the last
/// field, since a qualified reference keeps no path, so both are errors
/// that say how to write them.
#[test]
fn qualified_references_take_no_index_or_deep_path() {
    for (source, binding) in [
        ("f fn () { ::geo/items[1] }", "`items ::geo/items`"),
        ("f fn () { ::geo/config.db.host }", "`config ::geo/config`"),
        ("f fn () { ::geo/Shape.Circle[0] }", "`Shape ::geo/Shape`"),
        ("x ::geo/items[1]", "`items ::geo/items`"),
        ("x `${::geo/items[0]}`", "`items ::geo/items`"),
    ] {
        let error = parse_hot(source).expect_err(source);
        assert!(
            error
                .message
                .contains("A qualified reference can't be indexed")
                && error.message.contains(binding),
            "{source:?}: {error}"
        );
    }

    // A variant or one field, a call's result path, and a spaced bracket
    // still parse.
    for source in [
        "f fn () { ::geo/Shape.Circle }",
        "f fn () { ::geo/config.port }",
        "f fn () { ::geo/Shape.Circle(radius: 1.0) }",
        "f fn () { ::geo/items()[0] }",
        "f fn () { x ::geo/items [1] }",
    ] {
        assert!(parse_hot(source).is_ok(), "{source:?}");
    }
}

/// `!value` was a prefix that nothing read: `!done` ran as `done`.
#[test]
fn a_bang_prefix_is_a_parse_error() {
    for source in ["f fn (done) { !done }", "x !true", "f fn (r) { g(!r) }"] {
        let error = parse_hot(source).expect_err(source);
        assert!(
            error.message.contains("`!` is not an operator")
                && error.message.contains("not(value)"),
            "{source:?}: {error}"
        );
    }
}

/// A template expression runs to its own closing brace: a brace or a
/// backtick inside one of its strings or templates doesn't end it. It is one
/// expression, and `\$` writes a dollar that starts none.
#[test]
fn template_expressions_end_at_their_own_brace() {
    for source in [
        "msg `a ${concat(\"x\", \"}\")} b`\n",
        "msg `a ${get({k: \"}\"}, \"k\")} b`\n",
        "msg `a ${\"tick ` tick\"} b`\n",
        "msg `outer ${`inner ${name} {x}`} done`\n",
        "msg `cost \\${name} and \\$5`\n",
    ] {
        assert!(
            parse_hot(source).is_ok(),
            "{source:?}: {:?}",
            parse_hot(source).err()
        );
    }

    // What followed a complete expression was dropped without a word.
    for source in ["msg `t ${total 2} u`\n", "msg `t ${1 2 3}`\n"] {
        let error = parse_hot(source).expect_err(source);
        assert!(
            error.message.contains("one expression"),
            "{source:?}: {error}"
        );
    }
}

/// An error inside `${...}` points at its place in the file, not at the
/// start of the file, for single-line and block templates.
#[test]
fn template_expression_errors_point_into_the_file() {
    let source = "::t ns\n\nname \"x\"\nmsg `hello ${add(1, }`\n";
    let error = parse_hot_file(source, "t.hot").expect_err("bad expression");
    assert_eq!(error.message, "Expected value");
    // At the `}` that ends the expression early.
    let position = source.find(", }").unwrap() + 2;
    assert_eq!(
        (
            error.location.line,
            error.location.column,
            error.location.position
        ),
        (4, 21, position),
        "{error}"
    );
    assert_eq!(
        error.location.file.as_deref(),
        Some(std::path::Path::new("t.hot"))
    );

    // An expression that never closes: the error is at its `${`.
    let source = "::t ns\n\nmsg `outer ${add(1, 2) done`\n";
    let error = parse_hot_file(source, "t.hot").expect_err("unterminated");
    assert!(
        error
            .message
            .starts_with("Unterminated template expression"),
        "{error}"
    );
    assert_eq!(
        (
            error.location.line,
            error.location.column,
            error.location.position
        ),
        (3, 12, source.find("${").unwrap()),
        "{error}"
    );

    // Escapes before the expression don't shift it, and a block template
    // keeps its lines.
    let source = "msg `a\\tb ${add(1, ]}`\n";
    let error = parse_hot(source).expect_err("bad expression");
    assert_eq!(
        (error.location.line, error.location.position),
        (1, source.find(']').unwrap()),
        "{error}"
    );
    let source = "msg ```\n  one\n  two ${add(1, ]}\n  ```\n";
    let error = parse_hot(source).expect_err("bad expression");
    assert_eq!(
        (
            error.location.line,
            error.location.column,
            error.location.position
        ),
        (3, 16, source.find(']').unwrap()),
        "{error}"
    );

    // Lexer errors in an expression are placed the same way.
    let source = "x 1\nmsg `v ${12abc}`\n";
    let error = parse_hot_file(source, "t.hot").expect_err("lexer error");
    assert!(error.message.contains("Lexer error"), "{error}");
    assert_eq!(error.location.line, 2, "{error}");
    assert!(error.location.file.is_some(), "{error}");
}

/// The values in a template expression carry spans in the file, which
/// later diagnostics report.
#[test]
fn template_expression_spans_point_into_the_file() {
    let source = "x 1\nmsg `a ${missing-name} b`\n";
    let program = parse_hot(source).expect("parses");
    let value = program.namespaces[&NsPath::new()]
        .scope
        .vars
        .iter()
        .find(|(var, _)| var.sym.name() == "msg")
        .map(|(_, value)| value)
        .expect("msg");
    let Value::TemplateLiteral(template) = value else {
        panic!("{value:?}");
    };
    let Some(TemplatePart::Expression(expression)) = template.parts.get(1) else {
        panic!("{template:?}");
    };
    let Value::Ref(Ref::Var(VarRef { src: Some(src), .. })) = expression.as_ref() else {
        panic!("{expression:?}");
    };
    let position = source.find("missing-name").unwrap();
    assert_eq!(
        (src.line, src.column, src.position),
        (2, position - source.find("msg").unwrap() + 1, position)
    );
}

/// `Lbl type Str` with its constructors on the next line takes them, as a
/// record does; an alias followed by another declaration takes none.
#[test]
fn test_alias_takes_constructors_on_the_next_line() {
    let source = r#"
Lbl type Str
fn
(n: Int): Lbl { Lbl(Str(n)) },
(a: Int, b: Int): Lbl { Lbl(Str(add(a, b))) }

Qualified type ::other/Base
fn (n: Int): Qualified { Qualified(::other/Base(Str(n))) }

Plain type Int

after fn (): Int { 1 }
"#;
    let program = parse_hot(source).expect("parses");
    let ns = &program.namespaces[&NsPath::new()];
    let type_def = |name: &str| {
        ns.scope
            .vars
            .iter()
            .find_map(|(var, value)| match value {
                Value::TypeDef(def) if var.sym.name() == name => Some(def),
                _ => None,
            })
            .unwrap_or_else(|| panic!("{name} is a type"))
    };
    let lbl = type_def("Lbl");
    assert!(lbl.type_alias.is_some());
    assert_eq!(lbl.constructor_functions.as_ref().map(Vec::len), Some(2));
    let qualified = type_def("Qualified");
    assert!(qualified.type_alias.is_some());
    assert_eq!(
        qualified.constructor_functions.as_ref().map(Vec::len),
        Some(1),
        "a qualified alias takes its constructors too"
    );
    assert!(type_def("Plain").constructor_functions.is_none());
    assert!(
        ns.scope
            .vars
            .iter()
            .any(|(var, value)| var.sym.name() == "after" && matches!(value, Value::Fn(_)))
    );
}

fn parse_error(source: &str) -> ParseError {
    match parse_hot(source) {
        Ok(program) => panic!("`{source}` parses: {program:#?}"),
        Err(error) => error,
    }
}

/// The value bound to `name` at top level.
fn top_level(source: &str, name: &str) -> Value {
    parse_hot(source)
        .unwrap_or_else(|error| panic!("`{source}`: {error}"))
        .namespaces
        .values()
        .flat_map(|namespace| namespace.scope.vars.iter())
        .find(|(var, _)| var.sym.name() == name)
        .map(|(_, value)| value.clone())
        .unwrap_or_else(|| panic!("`{source}` doesn't bind `{name}`"))
}

/// A space before `(` or `[` never calls or indexes. Where the statement
/// can't bind the value either, that is an error at the bracket, not a call
/// (`add (1, 2)` was one) or two values (`xs [0]`).
#[test]
fn a_spaced_paren_or_index_in_a_value_is_an_error() {
    for source in [
        "y add (1, 2)",
        "g fn () {\n    y add (1, 2)\n}",
        "g fn () {\n    println(add (1, 2))\n}",
        "y [add (1, 2)]",
        "y {a: add (1, 2)}",
        "y 1 |> add (2)",
        "y ::hot::str/trim (\"a\")",
        "y m.f (3)",
        "y f(1).run (2)",
        "y make(1) (5)",
        "y cond { gt (1, 0) => 1 => 2 }",
    ] {
        let error = parse_error(source);
        assert!(
            error.message.contains("A space before `(` never calls"),
            "`{source}`: {error}"
        );
        let paren = source.rfind(" (").unwrap() + 1;
        assert_eq!(error.location.position, paren, "`{source}`: {error}");
    }
    for source in ["y m.xs [0]", "y f(1) [0]", "g fn () {\n    f(m.xs [0])\n}"] {
        let error = parse_error(source);
        assert!(
            error.message.contains("A space before `[` never indexes"),
            "`{source}`: {error}"
        );
    }
    // A Vec pattern after an arm's result is not an index.
    top_level("y match v { [] => m.xs [a] => a }", "y");
}

/// `[10, 20][1]` bound the Vec and dropped the index.
#[test]
fn only_a_name_or_a_call_is_indexed_or_called() {
    for (source, what) in [
        ("y [10, 20][1]", "indexed"),
        ("y (f(1))[0]", "indexed"),
        ("y (f)(1)", "called"),
        ("y (x) { x }[0]", "indexed"),
        // An access on any other value was dropped as well.
        ("y \"abc\"[1]", "indexed"),
        ("y \"abc\"(1)", "called"),
        ("y `abc`(1)", "called"),
        ("y `abc`[1]", "indexed"),
        ("y 5[1]", "indexed"),
        ("y 5(1)", "called"),
        ("y 5.5(1)", "called"),
        ("y true(1)", "called"),
        ("y null[1]", "indexed"),
        ("y {a: 1}[1]", "indexed"),
        ("y do { 5 }(3)", "called"),
        ("y match v { _ => 1 }(3)", "called"),
        ("f fn () { \"abc\"(1) }", "called"),
    ] {
        let error = parse_error(source);
        assert!(error.message.contains(what), "`{source}`: {error}");
    }
}

/// An adjacent `(` after a call calls its result.
#[test]
fn a_call_of_a_call_is_one_value() {
    let Value::FnCall(outer) = top_level("y make(1)(2, 3)", "y") else {
        panic!("a call")
    };
    assert_eq!(outer.args.len(), 2);
    let Value::FnCall(inner) = *outer.function else {
        panic!("the callee is a call, got {:?}", outer.function)
    };
    assert_eq!(inner.args.len(), 1);

    let Value::FnCall(method) = top_level("y make(1).run(2)", "y") else {
        panic!("a call")
    };
    assert!(
        matches!(&*method.function, Value::FnCall(call)
            if call.result_path == Some(DeepPath::Key("run".to_string()))),
        "{:?}",
        method.function
    );
}

/// An adjacent `(` after a lambda calls it. The argument used to become a
/// statement of its own.
#[test]
fn a_call_of_a_lambda_is_one_value() {
    for source in ["y (x) { x }(1)", "y %(add(%, 1))(1)"] {
        let Value::FnCall(call) = top_level(source, "y") else {
            panic!("`{source}` is a call")
        };
        assert_eq!(call.args.len(), 1, "`{source}`");
        assert!(matches!(&*call.function, Value::Lambda(_)), "`{source}`");
    }
}

/// A `cond` body holds arms. A condition without `=>`, or a binding, was
/// taken as a branch of its own.
#[test]
fn a_cond_condition_needs_its_arrow() {
    for (source, line) in [
        (
            "f fn cond (x: Int): Str {\n    gt(x, 1) => \"a\"\n    gt(x, 0) \"b\"\n}",
            3,
        ),
        (
            "f fn cond (x: Int): Str {\n    y 5\n    gt(x, y) => \"a\"\n}",
            2,
        ),
        (
            "f fn cond (x: Int): Str {\n    y: Int 5\n    gt(x, y) => \"a\"\n}",
            2,
        ),
        ("f fn cond-all (x: Int) {\n    gt(x, 1) => 1\n    x\n}", 3),
        ("y cond {\n    gt(x, 1) => 1\n    true { 2 }\n}", 3),
        ("y cond {\n    z: Int 5\n    => z\n}", 2),
        (
            "g fn () {\n    y cond-all {\n        true => 1\n        2\n    }\n}",
            4,
        ),
    ] {
        let error = parse_error(source);
        assert!(error.message.contains("has no `=>`"), "`{source}`: {error}");
        assert_eq!(error.location.line, line, "`{source}`: {error}");
    }
    // An arrow may start the next line, so this is one arm.
    parse_hot("y cond {\n    gt(x, 1)\n    => 2\n}").expect("parses");
}

/// A broken definition reports its own error. The parser used to retry it
/// as a bare expression and report that the token after the name was not
/// expected.
#[test]
fn a_definition_reports_the_error_inside_it() {
    for (source, broken) in [
        ("x [1, 2", None),
        ("x add(1, ])", Some("]")),
        ("x {a: 1, b: }", Some("}")),
        ("f fn (x: Int) { add(x, ]) }", Some("]")),
        ("T type { a: ] }", Some("]")),
    ] {
        let error = parse_error(source);
        let expected = broken.map_or(source.len(), |token| source.find(token).unwrap());
        assert!(
            error.location.position.abs_diff(expected) <= 2,
            "`{source}` is broken at {expected}: {error} (at {})",
            error.location.position
        );
    }
    // A name a pipe reads is still a bare expression.
    parse_hot("xs [1]\nxs |> length()\nxs\n  |> length()").expect("parses");
    // So is a name that ends the file.
    parse_hot("xs [1]\nxs\n").expect("parses");
}

/// `%(expr)` is a lambda whatever is inside.
#[test]
fn an_explicit_lambda_needs_no_placeholder() {
    for (source, arity) in [
        ("f %(7)", 0),
        ("f %(add(1, 2))", 0),
        ("f %(%)", 1),
        ("f %(add(%, 1))", 1),
        ("f %(%2)", 2),
        ("f %(xs[%])", 1),
        ("f %(xs(1)[%2])", 2),
        ("f %({...base, id: %})", 1),
        ("f %({...base, id: {n: %3}})", 3),
    ] {
        let value = top_level(source, "f");
        let Value::Lambda(lambda) = &value else {
            panic!("`{source}` is {value:?}")
        };
        assert_eq!(lambda.args.args.len(), arity, "`{source}`");
        assert!(!contains_placeholder(&lambda.body), "`{source}`: {value:?}");
    }
}

/// Layouts that read one way only.
#[test]
fn values_may_continue_on_the_next_line() {
    for source in [
        "x (\n    1\n)",
        "x (\n    1,\n    2,\n)",
        "x %(\n    add(%, 1)\n)",
        "x parallel(\n    1,\n    2\n)",
        "f fn (a: Int, ...rest: Int,) { a }",
        "f fn (\n    a: Int,\n    ...rest: Int,\n) { a }",
        "f fn cond (a: Int, ...rest: Int,) { => a }",
        "x cond {\n    true =>\n        1\n    =>\n        2\n}",
        "x match v {\n    1 =>\n        1\n    _ =>\n        2\n}",
        "f fn match (v: Any) {\n    Int =>\n        1\n    =>\n        2\n}",
        "x {\n    a:\n        1,\n    b: 2\n}",
        "f fn () {\n    x /* a\n    b */ 5\n    x\n}",
    ] {
        parse_hot(source).unwrap_or_else(|error| panic!("`{source}`: {error}"));
    }
    // A rest parameter is still the last one.
    parse_error("f fn (...rest: Int, a: Int) { a }");
}

/// Overloads mix flow keywords and plain bodies in any order. A `(` after a
/// flow overload's comma ended the list.
#[test]
fn overloads_mix_flow_keywords_and_plain_bodies() {
    for (source, count) in [
        ("f fn (a) { 1 },\ncond (a, b) { => 2 },\n(a, b, c) { 3 }", 3),
        ("f fn cond (a) { => 1 }, (a, b) { 2 }", 2),
        ("f fn cond (a) { => 1 },\nz 1", 1),
    ] {
        let value = top_level(source, "f");
        assert!(
            matches!(&value, Value::Fn(defs) if defs.len() == count),
            "`{source}`: {value:?}"
        );
    }
    let Value::TypeDef(def) = top_level(
        "T type { a: Int } fn (a: Int): T { T({a: a}) },\ncond (a: Int, b: Int): T { => T({a: a}) }",
        "T",
    ) else {
        panic!("a type")
    };
    assert_eq!(def.constructor_functions.map(|fns| fns.len()), Some(2));
}

/// Positions count characters. At the end of the file they counted bytes.
#[test]
fn an_error_at_the_end_of_the_file_counts_characters() {
    let source = "x \"é…→\"\ny [1, 2";
    let error = parse_error(source);
    assert!(
        error.location.position <= source.chars().count(),
        "{error}: {}",
        error.location.position
    );
    assert!(error.format_error(source, false).is_some());
}

/// Checking each positional argument against all earlier ones for a name
/// made a call with many arguments quadratic.
#[test]
fn a_call_with_many_arguments_parses_in_linear_time() {
    let parse = |count: usize| {
        let source = format!("x f({})", "1, ".repeat(count));
        let start = std::time::Instant::now();
        parse_hot(&source).expect("parses");
        start.elapsed()
    };
    parse(1_000);
    let small = parse(4_000).max(std::time::Duration::from_millis(5));
    let large = parse(64_000);
    assert!(large < small * 100, "{small:?} then {large:?}");
}

/// The program `source` is, without where its parts are.
fn program_of(source: &str) -> String {
    let program = parse_hot(source).unwrap_or_else(|error| panic!("{source}\n{error:?}"));
    // The name of a `where` has its line and column in it.
    let position =
        regex::Regex::new(r"(line|column|position|length): \d+|([wW]here-\w+)-\d+-\d+").unwrap();
    let program = format!("{program:?}");
    position.replace_all(&program, "$1$2").into_owned()
}

#[test]
fn each_fn_after_a_name_adds_a_version_as_a_comma_does() {
    for (repeated, commas) in [
        (
            "f fn (a) { 1 }\nfn (a, b) { 2 }\nfn () { 3 }",
            "f fn (a) { 1 },\n(a, b) { 2 },\n() { 3 }",
        ),
        (
            "f fn (a) { 1 } fn (a, b) { 2 }",
            "f fn (a) { 1 }, (a, b) { 2 }",
        ),
        (
            "f\nmeta {doc: \"d\"}\nfn (a) { 1 }\n\n// more\n\nfn (a, b) { 2 }",
            "f\nmeta {doc: \"d\"}\nfn (a) { 1 },\n(a, b) { 2 }",
        ),
        (
            "f fn (a) { 1 },\n(a, b) { 2 }\nfn () { 3 },\nfn (a, b, c) { 4 }",
            "f fn (a) { 1 },\n(a, b) { 2 },\n() { 3 },\n(a, b, c) { 4 }",
        ),
        (
            "f fn cond (a) { a => { 1 } }\nfn match (a, b: Str) { \"x\" => { 2 } }",
            "f fn cond (a) { a => { 1 } },\nmatch (a, b: Str) { \"x\" => { 2 } }",
        ),
        (
            "f fn (a: Int): Int where gt(%.a, 1) { 1 }\nfn (a: Int where lt(%, 9), b) { 2 }",
            "f fn (a: Int): Int where gt(%.a, 1) { 1 },\n(a: Int where lt(%, 9), b) { 2 }",
        ),
        (
            "T type { x: Int }\nfn (s: Str): T { T({x: 1}) }\nfn (): T { T({x: 2}) }",
            "T type { x: Int }\nfn (s: Str): T { T({x: 1}) },\n(): T { T({x: 2}) }",
        ),
        (
            "T type Int\nfn (s: Str): T { T(1) }\nfn (): T { T(2) }",
            "T type Int\nfn (s: Str): T { T(1) },\n(): T { T(2) }",
        ),
        (
            "T type fn (s: Str): T { T({}) } fn (): T { T({}) }",
            "T type fn (s: Str): T { T({}) }, (): T { T({}) }",
        ),
        (
            "T -> Str\nfn (t: T): Str { \"a\" }\nfn (t: T, n: Int): Str { \"b\" }",
            "T -> Str\nfn (t: T): Str { \"a\" },\n(t: T, n: Int): Str { \"b\" }",
        ),
    ] {
        assert_eq!(program_of(repeated), program_of(commas), "{repeated}");
    }
}

#[test]
fn meta_belongs_to_the_name_wherever_it_is_in_a_definition() {
    for definition in [
        ["f", "fn (a) { 1 }", "fn (a, b) { 2 }"],
        ["T", "type { x: Int }", "fn (s: Str): T { T({x: 1}) }"],
        ["T type Int", "fn (s: Str): T { T(1) }", "fn (): T { T(2) }"],
        [
            "T -> Str",
            "fn (t: T): Str { \"a\" }",
            "fn (t: T, n: Int): Str { \"b\" }",
        ],
    ] {
        let [name, first, second] = definition;
        let meta = "meta {doc: \"d\", level: 1}";
        let expected = program_of(&format!("{name}\n{meta}\n{first}\n{second}\n\nz 1"));
        assert!(expected.contains("level"));
        for source in [
            format!("{name}\n{first}\n{meta}\n{second}\n\nz 1"),
            format!("{name}\n{first}\n{second}\n{meta}\n\nz 1"),
            format!("{name} meta {{doc: \"d\"}} {first}\nmeta {{level: 1}}\n{second}\n\nz 1"),
            format!("{name}\n{first}\nmeta {{doc: \"d\"}}\n{second}\n\nmeta {{level: 1}}\nz 1"),
            format!(
                "{name} meta {{doc: \"d\", level: 0}}\n{first}\n{second}\nmeta {{level: 1}}\nz 1"
            ),
        ] {
            assert_eq!(program_of(&source), expected, "{source}");
        }
    }
}

#[test]
fn a_meta_on_a_later_line_of_a_body_is_a_local() {
    let has_local = |body: &str| {
        let program = parse_hot(&format!("f fn () {{\n    {body}\n    0\n}}")).unwrap();
        format!("{program:?}").contains("sym: String(\"meta\")")
    };
    assert!(!has_local("x 1 meta {a: 1}"));
    for definition in [
        "x 1",
        "x 1 meta {doc: \"d\"}",
        "x 1 meta {doc: \"d\"} meta [\"t\"]",
        "x type { n: Int } meta {doc: \"d\"}",
        "x type Int meta {doc: \"d\"}",
        "x enum { A, B } meta {doc: \"d\"}",
    ] {
        let body = format!("{definition}\n    meta {{a: 1}}");
        assert!(has_local(&body), "{body}");
    }
}

#[test]
fn a_local_type_takes_the_next_fn_as_its_constructor() {
    for local in [
        "T type { n: Int }\n    fn (s: Str): T { T({n: 1}) }",
        "T type Int\n    fn (s: Str): T { T(1) }",
        "T type fn (s: Str): T { T({n: 1}) }",
    ] {
        let program = format!(
            "{:?}",
            parse_hot(&format!("f fn () {{\n    {local}\n}}")).unwrap()
        );
        assert!(program.contains("constructor_functions: Some("), "{local}");
    }
}

#[test]
fn metas_of_both_forms_are_kept() {
    let meta = |source: &str| {
        let program = parse_hot(source).unwrap();
        let namespace = program.namespaces.values().next().unwrap();
        let (var, _) = namespace.scope.vars.iter().next().unwrap();
        var.meta.as_ref().unwrap().val.clone()
    };
    let both = crate::val!({"doc": "d", "test": true});
    assert_eq!(
        meta("f meta {doc: \"d\"} meta [\"test\"] fn () { 1 }"),
        both
    );
    assert_eq!(
        meta("f meta {doc: \"d\"} fn () { 1 } meta [\"test\"]"),
        both
    );
    assert_eq!(meta("f meta {doc: \"d\"} meta \"test\" fn () { 1 }"), both);
    assert_eq!(
        meta("T meta [\"test\"] type { x: Int } meta {doc: \"d\"}"),
        crate::val!({"test": true, "doc": "d"})
    );
    // One on its own is what was written.
    assert_eq!(meta("f fn () { 1 } meta [\"test\"]"), crate::val!(["test"]));
}

#[test]
fn a_fn_that_ends_a_body_or_follows_a_value_is_its_own() {
    let program = parse_hot("f fn (n) {\n    g fn (x) { x }\n    fn (y) { n }\n}").unwrap();
    let namespace = program.namespaces.values().next().unwrap();
    let (_, value) = namespace.scope.vars.iter().next().unwrap();
    let Value::Fn(versions) = value else {
        panic!("{value:?}");
    };
    assert_eq!(versions.len(), 1);
    let Value::Flow(body) = &versions[0].body else {
        panic!("{:?}", versions[0].body);
    };
    // `g`, its value, and the function returned.
    assert_eq!(body.expressions.len(), 3, "{body:?}");

    for source in [
        "n 1\nfn (x) { x }",
        "E enum { A, B }\nfn (s: Str): E { E.A }",
    ] {
        let program = parse_hot(source).unwrap();
        let namespace = program.namespaces.values().next().unwrap();
        assert_eq!(namespace.scope.vars.len(), 2, "{source}");
    }
}
