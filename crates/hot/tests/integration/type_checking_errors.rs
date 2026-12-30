// Comprehensive Type Checking Error Tests for Hot Language
//
// This test suite validates that the type checker correctly identifies
// and reports various type errors with helpful error messages.

use hot::lang::compiler::Compiler;
use hot::lang::errors::CompilerError;
use hot::lang::parser;
use std::path::Path;

/// Helper function to compile Hot code and extract type errors
fn compile_and_get_type_errors(source: &str) -> Vec<CompilerError> {
    let mut compiler = Compiler::new();

    // Parse the test source code
    let test_program = match parser::parse_hot(source) {
        Ok(program) => program,
        Err(parse_error) => {
            panic!("Parse error in test source: {}", parse_error);
        }
    };

    // Build a comprehensive program that includes hot-std
    let mut comprehensive_program = build_program_with_hot_std(test_program);

    // Attempt compilation with validation (includes type checking)
    match compiler.compile_program(&mut comprehensive_program) {
        Ok(()) => vec![], // No errors
        Err(errors) => errors.errors,
    }
}

/// Helper function to compile Hot code and extract non-fatal compiler warnings
fn compile_and_get_warnings(source: &str) -> Vec<CompilerError> {
    let mut compiler = Compiler::new();

    let test_program = match parser::parse_hot(source) {
        Ok(program) => program,
        Err(parse_error) => {
            panic!("Parse error in test source: {}", parse_error);
        }
    };

    let mut comprehensive_program = build_program_with_hot_std(test_program);
    let _ = compiler.compile_program(&mut comprehensive_program);
    compiler.diagnostics().warnings.clone()
}

/// Build a program that includes hot-std for realistic testing
fn build_program_with_hot_std(test_program: hot::lang::ast::Program) -> hot::lang::ast::Program {
    use hot::lang::ast::Program;
    use std::path::Path;

    let mut comprehensive_program = Program {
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
            && let Ok(hot_std_program) = load_hot_std_from_path(hot_std_path)
        {
            // Add hot-std namespaces
            for (ns_path, namespace) in hot_std_program.namespaces {
                comprehensive_program.namespaces.insert(ns_path, namespace);
            }
            break;
        }
    }

    // Add test program namespaces
    for (ns_path, namespace) in test_program.namespaces {
        comprehensive_program.namespaces.insert(ns_path, namespace);
    }

    comprehensive_program
}

/// Load hot-std from a specific path
fn load_hot_std_from_path(
    hot_std_path: &str,
) -> Result<hot::lang::ast::Program, Box<dyn std::error::Error>> {
    use hot::lang::ast::Program;
    use std::fs;

    let mut program = Program {
        namespaces: Default::default(),
        current_namespace: hot::lang::ast::NsPath::new(),
    };

    // Recursively find all .hot files in hot-std
    fn find_hot_files(dir: &Path, files: &mut Vec<std::path::PathBuf>) -> std::io::Result<()> {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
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
            && let Ok(file_program) = parser::parse_hot(&content)
        {
            for (ns_path, namespace) in file_program.namespaces {
                program.namespaces.insert(ns_path, namespace);
            }
        }
    }

    Ok(program)
}

/// Compile `files` (path, source) after hot-std the way the engine does: each
/// file parsed with its path and merged member-wise, so namespaces can span
/// files. Returns the compile errors.
fn compile_files_and_get_errors(files: &[(&str, &str)]) -> Vec<CompilerError> {
    compile_files(files).0
}

/// Like [`compile_files_and_get_errors`], returning the errors and the
/// warnings.
pub(crate) fn compile_files(files: &[(&str, &str)]) -> (Vec<CompilerError>, Vec<CompilerError>) {
    use hot::lang::engine::discover::merge_program_namespaces_strict;

    let hot_std_src = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../hot/pkg/hot-std/src");
    let hot_std_files =
        hot::lang::engine::Engine::discover_hot_files(&hot_std_src.to_string_lossy()).unwrap();
    assert!(
        !hot_std_files.is_empty(),
        "no hot-std files in {:?}",
        hot_std_src
    );

    let mut sources = Vec::new();
    for path in &hot_std_files {
        sources.push((path.clone(), std::fs::read_to_string(path).unwrap()));
    }
    for (path, source) in files {
        sources.push((path.to_string(), source.to_string()));
    }

    let mut program = hot::lang::ast::Program {
        namespaces: Default::default(),
        current_namespace: hot::lang::ast::NsPath::new(),
    };
    for (path, source) in &sources {
        let parsed = parser::parse_hot_file(source, path)
            .unwrap_or_else(|e| panic!("Parse error in {}: {}", path, e));
        merge_program_namespaces_strict(&mut program.namespaces, parsed.namespaces).unwrap();
    }

    let mut compiler = Compiler::new();
    let errors = match compiler.compile_program(&mut program) {
        Ok(()) => vec![],
        Err(errors) => errors.errors,
    };
    (errors, compiler.diagnostics().warnings.clone())
}

/// Assert `errors` has a nested-placeholder error on `nested_line` and a
/// no-`Fn`-slot `%` error at `loose_line:loose_column`, both in `file`.
fn assert_placeholder_errors_in(
    errors: &[CompilerError],
    file: &str,
    nested_line: usize,
    (loose_line, loose_column): (usize, usize),
) {
    let find = |predicate: fn(&CompilerError) -> bool| {
        errors
            .iter()
            .find(|e| predicate(e))
            .and_then(|e| e.location())
            .map(|l| (l.file.clone(), l.line, l.column))
    };
    let file = Some(std::path::PathBuf::from(file));

    let nested = find(|e| matches!(e, CompilerError::NestedPlaceholder { .. }));
    assert_eq!(
        nested.map(|(f, line, _)| (f, line)),
        Some((file.clone(), nested_line)),
        "nested-placeholder location. Errors: {:?}",
        errors
    );
    let loose =
        find(|e| matches!(e, CompilerError::CallLibError { func_name, .. } if func_name == "%"));
    assert_eq!(
        loose,
        Some((file, loose_line, loose_column)),
        "no-`Fn`-slot `%` location. Errors: {:?}",
        errors
    );
}

/// Helper function to check if errors contain a specific error type
fn has_error_type<F>(errors: &[CompilerError], predicate: F) -> bool
where
    F: Fn(&CompilerError) -> bool,
{
    errors.iter().any(predicate)
}

#[cfg(test)]
mod type_checking_tests {
    use super::*;

    #[test]
    fn test_basic_type_inference() {
        let source = r#"
            ::test ns

            x 42
            y "hello"
            z true
        "#;

        let errors = compile_and_get_type_errors(source);
        assert!(
            errors.is_empty(),
            "Basic type inference should not produce errors"
        );
    }

    #[test]
    fn test_function_call_type_checking() {
        let source = r#"
            ::test ns

            add fn (a: Int, b: Int): Int {
                ::hot::math/add(a, b)
            }

            result add(1, 2)
        "#;

        let errors = compile_and_get_type_errors(source);
        assert!(
            errors.is_empty(),
            "Valid function call should not produce errors"
        );
    }

    #[test]
    fn test_type_mismatch_in_function_call() {
        let source = r#"
            ::test ns

            add fn (a: Int, b: Int): Int {
                ::hot::math/add(a, b)
            }

            result add("hello", "world")
        "#;

        let errors = compile_and_get_type_errors(source);

        // Should have type mismatch errors for string arguments to int parameters
        assert!(!errors.is_empty(), "Type mismatch should produce errors");
        assert!(
            has_error_type(&errors, |e| matches!(e, CompilerError::TypeMismatch { .. })),
            "Should contain type mismatch error"
        );
    }

    #[test]
    fn test_invalid_union_types() {
        let source = r#"
            ::test ns

            process fn (value: Int | Str | Bool): Any {
                value
            }

            result process(42)
        "#;

        let errors = compile_and_get_type_errors(source);
        // Union types should be valid in Hot
        assert!(
            errors.is_empty(),
            "Valid union types should not produce errors"
        );
    }

    #[test]
    fn test_optional_type_handling() {
        let source = r#"
            ::test ns

            maybe_process fn (value: Int?): Str {
                ::hot::bool/if(value, ::hot::type/Str(value), "null")
            }

            result1 maybe_process(42)
            result2 maybe_process(null)
        "#;

        let errors = compile_and_get_type_errors(source);
        // Optional types should be handled correctly
        assert!(
            errors.is_empty(),
            "Valid optional type usage should not produce errors"
        );
    }

    #[test]
    fn test_generic_type_validation() {
        let source = r#"
            ::test ns

            Container type {
                value: T
            }

            container Container({"value": 42})
        "#;

        let errors = compile_and_get_type_errors(source);

        // Should have generic arity error - T is not declared as a generic parameter
        assert!(
            !errors.is_empty(),
            "Undeclared generic parameter should produce errors"
        );
        assert!(
            has_error_type(&errors, |e| matches!(
                e,
                CompilerError::InvalidGenericArity { .. }
            )),
            "Should contain invalid generic arity error"
        );
    }

    #[test]
    fn test_type_implementation_validation() {
        let source = r#"
            ::test ns

            Point type {
                x: Int,
                y: Int
            }

            Point -> Str fn (p: Point): Int {
                ::hot::math/add(p.x, p.y)
            }
        "#;

        let errors = compile_and_get_type_errors(source);

        // Should have implementation error - return type should be Str, not Int
        assert!(
            !errors.is_empty(),
            "Invalid implementation should produce errors"
        );
        assert!(
            has_error_type(&errors, |e| matches!(
                e,
                CompilerError::InvalidImplementation { .. }
            )),
            "Should contain invalid implementation error"
        );
    }

    #[test]
    fn test_type_implementation_accepts_struct_shaped_map_return() {
        let source = r#"
            ::test ns

            Source type { value: Int }
            Target type { value: Int }

            Source -> Target fn (s: Source): Target {
                {value: s.value}
            }
        "#;

        let errors = compile_and_get_type_errors(source);
        assert!(
            errors.is_empty(),
            "Implementation returning a matching record should compile. Got: {:?}",
            errors
        );
    }

    #[test]
    fn test_lazy_parameter_validation() {
        let source = r#"
            ::test ns

            conditional fn (pred: Bool, lazy then: Any, lazy else: Any): Any {
                if(pred, then, else)
            }

            result conditional(true, 42, "hello")
        "#;

        let errors = compile_and_get_type_errors(source);
        // Lazy parameters should be valid in conditional contexts
        assert!(
            errors.is_empty(),
            "Valid lazy parameter usage should not produce errors"
        );
    }

    #[test]
    fn test_variadic_parameter_validation() {
        let source = r#"
            ::test ns

            sum fn (first: Int, ...rest: Int): Int {
                ::hot::coll/reduce(rest, ::hot::math/add, first)
            }

            result sum(1, 2, 3, 4, 5)
        "#;

        let errors = compile_and_get_type_errors(source);
        // Variadic parameters should be valid
        assert!(
            errors.is_empty(),
            "Valid variadic parameter usage should not produce errors"
        );
    }

    #[test]
    fn test_flow_type_validation() {
        let source = r#"
            ::test ns

            process_data fn (data: Vec<Int>): Vec<Str> {
                data |> map((x) { ::hot::type/Str(x) })
            }

            result process_data([1, 2, 3])
        "#;

        let errors = compile_and_get_type_errors(source);
        // Flow with proper type transformations should be valid
        assert!(
            errors.is_empty(),
            "Valid flow type usage should not produce errors"
        );
    }

    #[test]
    fn test_incompatible_flow_branches() {
        let source = r#"
            ::test ns

            mixed_result fn (flag: Bool): Any {
                cond {
                    flag => { 42 }
                    => { "hello" }
                }
            }

            result mixed_result(true)
        "#;

        let errors = compile_and_get_type_errors(source);
        // Mixed return types in conditional flow should be handled as union types
        assert!(
            errors.is_empty(),
            "Mixed flow branches should be handled as union types"
        );
    }

    #[test]
    fn test_circular_type_reference() {
        let source = r#"
            ::test ns

            Node type {
                value: Int,
                next: Node?
            }

            node Node({"value": 1, "next": null})
        "#;

        let errors = compile_and_get_type_errors(source);
        // Self-referential types with optional should be valid
        assert!(
            errors.is_empty(),
            "Self-referential optional types should be valid"
        );
    }

    #[test]
    fn test_missing_type_implementation() {
        let source = r#"
            ::test ns

            CustomType type {
                value: Str
            }

            custom CustomType({"value": "test"})
            result ::hot::type/Int(custom)
        "#;

        let errors = compile_and_get_type_errors(source);

        // Should have missing implementation error - CustomType doesn't implement Int
        assert!(
            !errors.is_empty(),
            "Missing type implementation should produce errors"
        );
        assert!(
            has_error_type(&errors, |e| matches!(
                e,
                CompilerError::MissingTypeImplementation { .. }
            )),
            "Should contain missing type implementation error"
        );
    }

    #[test]
    fn test_namespace_qualified_types() {
        let source = r#"
            ::test ns

            use_core_types fn (): Any {
                int_val ::hot::type/Int(42)
                str_val ::hot::type/Str("hello")
                bool_val ::hot::type/Bool(true)
                [int_val, str_val, bool_val]
            }

            result use_core_types()
        "#;

        let errors = compile_and_get_type_errors(source);
        // Namespace-qualified core types should be valid
        assert!(
            errors.is_empty(),
            "Namespace-qualified core types should be valid"
        );
    }

    #[test]
    fn test_complex_generic_types() {
        let source = r#"
            ::test ns

            process_map fn (data: Map<Str, Int>): Vec<Str> {
                data
                |> ::hot::coll/keys
                |> ::hot::coll/map((key) { key })
            }

            result process_map({"a": 1, "b": 2})
        "#;

        let errors = compile_and_get_type_errors(source);
        // Complex generic type usage should be valid
        assert!(
            errors.is_empty(),
            "Complex generic type usage should be valid"
        );
    }

    #[test]
    fn test_type_annotation_validation() {
        let source = r#"
            ::test ns

            invalid_annotation fn (x: NonExistentType): Int {
                42
            }
        "#;

        let errors = compile_and_get_type_errors(source);

        // Type annotation validation is working correctly

        // Should have unresolved type error
        assert!(
            !errors.is_empty(),
            "Invalid type annotation should produce errors"
        );
        assert!(
            has_error_type(&errors, |e| matches!(
                e,
                CompilerError::UnresolvedType { .. }
            )),
            "Should contain unresolved type error"
        );
    }

    #[test]
    fn test_struct_constraint_preserves_known_extra_fields() {
        let source = r#"
            ::test ns

            A type { a: Int }
            B type { a: Int, b: Int }

            m {a: 1, b: 2}
            x: A m
            y: B x
            z x.b
        "#;

        let errors = compile_and_get_type_errors(source);
        assert!(
            errors.is_empty(),
            "Known extra fields should be preserved through struct constraints. Got: {:?}",
            errors
        );

        let warnings = compile_and_get_warnings(source);
        assert!(
            warnings.is_empty(),
            "Preserved known field access should not warn. Got: {:?}",
            warnings
        );
    }

    #[test]
    fn test_constructor_preserves_known_extra_fields() {
        let source = r#"
            ::test ns

            A type { a: Int }

            x A({a: 1, b: 2})
            z x.b
        "#;

        let errors = compile_and_get_type_errors(source);
        assert!(
            errors.is_empty(),
            "Constructor should compile: {:?}",
            errors
        );

        let warnings = compile_and_get_warnings(source);
        assert!(
            warnings.is_empty(),
            "Constructor should preserve known extra field b. Got: {:?}",
            warnings
        );
    }

    #[test]
    fn test_unknown_field_on_narrow_struct_is_warning() {
        let source = r#"
            ::test ns

            A type { a: Int }

            read-b fn (value: A): Any {
                value.b
            }
        "#;

        let errors = compile_and_get_type_errors(source);
        assert!(
            errors.is_empty(),
            "Unknown field rollout should not fail compilation. Got: {:?}",
            errors
        );

        let warnings = compile_and_get_warnings(source);
        assert!(
            has_error_type(&warnings, |e| matches!(
                e,
                CompilerError::UnknownField {
                    type_name,
                    field_name,
                    ..
                } if type_name == "A" && field_name == "b"
            )),
            "Expected unknown-field warning for A.b. Got: {:?}",
            warnings
        );
    }

    // A field read straight off a call's result is checked against the type
    // the callee declares it returns, and off a constructor's result against
    // the constructed type, as a typed binding or parameter is.
    #[test]
    fn test_unknown_field_on_call_and_constructor_result_warns() {
        let source = r#"
            ::f::main ns

            Activity type {
                paid: "yes" | "no",
                role: Str,
            }

            activity-of fn (m: Map): Activity { Activity(m) }

            by-call fn (m: Map): Bool { eq(activity-of(m).payed, "yes") }

            by-binding fn (m: Map): Bool {
                a: Activity activity-of(m)
                eq(a.payed, "yes")
            }

            by-param fn (a: Activity): Bool { eq(a.payed, "yes") }

            by-ctor fn (m: Map): Bool { eq(Activity(m).payed, "yes") }
        "#;

        let errors = compile_and_get_type_errors(source);
        assert!(errors.is_empty(), "Should compile. Got: {:?}", errors);

        let warnings = compile_and_get_warnings(source);
        assert_eq!(
            unknown_fields(&warnings),
            vec![("Activity".to_string(), "payed".to_string()); 4],
            "Each read of `payed` should warn. Got: {:?}",
            warnings
        );
    }

    #[test]
    fn test_known_fields_on_call_and_constructor_results_do_not_warn() {
        let source = r#"
            ::test ns

            Activity type { paid: Bool, role: Str }

            activity-of fn (m: Map): Activity { Activity(m) }
            maybe-activity fn (m: Map): Activity? { Activity(m) }
            activities fn (m: Map): Vec<Activity> { [Activity(m)] }
            as-map fn (m: Map): Map { m }
            undeclared fn (m: Map) { m }

            reads fn (m: Map): Vec {
                [
                    activity-of(m).paid,
                    maybe-activity(m).role,
                    activities(m)[0].role,
                    Activity(m).role,
                    Activity({paid: true, role: "r", note: "n"}).note,
                    as-map(m).anything,
                    undeclared(m).anything,
                ]
            }
        "#;

        let errors = compile_and_get_type_errors(source);
        assert!(errors.is_empty(), "Should compile. Got: {:?}", errors);

        let warnings = compile_and_get_warnings(source);
        assert!(
            unknown_fields(&warnings).is_empty(),
            "Known fields and untyped results should not warn. Got: {:?}",
            warnings
        );
    }

    // An untyped binding of a call takes the type the callee declares it
    // returns, as an annotation would give it, wherever the binding is made.
    #[test]
    fn test_unknown_field_on_untyped_binding_of_call_warns() {
        let source = r#"
            ::test ns

            Activity type { paid: Bool, role: Str }

            activity-of fn (m: Map): Activity { Activity(m) }

            top activity-of({paid: true, role: "r"})
            by-top fn (): Bool { top.payed }

            by-local fn (m: Map): Bool {
                a activity-of(m)
                a.payed
            }

            by-pipe fn (m: Map): Bool {
                a m |> activity-of()
                a.payed
            }

            by-parallel fn (m: Map): Bool {
                data parallel {
                    a activity-of(m)
                    b a.payed
                }
                data.b
            }
        "#;

        let errors = compile_and_get_type_errors(source);
        assert!(errors.is_empty(), "Should compile. Got: {:?}", errors);

        let warnings = compile_and_get_warnings(source);
        assert_eq!(
            unknown_fields(&warnings),
            vec![("Activity".to_string(), "payed".to_string()); 4],
            "Each read of `payed` should warn. Got: {:?}",
            warnings
        );
    }

    // The binding still holds the call's Result: checks that take a Result
    // and match arms naming its variants accept it, a deep set adds a field,
    // and a call declaring no return type, or a `Result`, leaves the binding
    // untyped, since consuming that Result gives a value it does not name.
    #[test]
    fn test_untyped_binding_of_call_keeps_result_uses() {
        let source = r#"
            ::test ns

            Activity type { paid: Bool, role: Str }

            activity-of fn (m: Map): Activity { Activity(m) }
            maybe-activity fn (m: Map): Activity? { Activity(m) }
            safe fn (n: Int): Int { if(eq(n, 0), err("zero"), n) }
            wrapped fn (n: Int): Result { ok(n) }
            undeclared fn (m: Map) { m }
            takes-map fn (m: Map): Map { m }
            takes-int fn (n: Int): Int { n }

            top ok(10)
            by-top-result fn (): Int { takes-int(top) }

            by-result fn (): Int {
                r wrapped(1)
                takes-int(r)
            }

            known fn (m: Map): Vec {
                a activity-of(m)
                b maybe-activity(m)
                c undeclared(m)
                [a.paid, b.role, c.anything]
            }

            by-match fn (): Str {
                r safe(0)
                match r {
                    Result.Ok => { "ok" }
                    Result.Err => { "err" }
                }
            }

            by-checks fn (): Vec {
                r safe(0)
                [is-ok(r), is-err(r), or(r, 5), r |> if-ok((v) { add(v, 1) }) |> if-err(0)]
            }

            by-deep-set fn (m: Map): Map {
                a activity-of(m)
                a.extra 1
                takes-map(merge(a, {x: 1}))
            }

            by-local-fn fn (m: Map, f: Fn): Any {
                a f(m)
                a.anything
            }
        "#;

        let errors = compile_and_get_type_errors(source);
        assert!(errors.is_empty(), "Should compile. Got: {:?}", errors);

        let warnings = compile_and_get_warnings(source);
        assert!(
            warnings.is_empty(),
            "Result uses of a call binding should not warn. Got: {:?}",
            warnings
        );
    }

    // Inside a type arm, a subject typed as a union holds the member the arm
    // names, so a field read there is checked against that member alone.
    #[test]
    fn test_type_arm_narrows_union_subject() {
        let source = r#"
            ::test ns

            Image type { data: Str }
            Failure type { status: Int }

            generate fn (m: Map): Image | Failure { Image({data: "d"}) }

            read fn (m: Map): Any {
                response generate(m)
                match response {
                    Failure => { response.status }
                    Image => { response.data }
                }
            }

            typed fn (m: Map): Any {
                response: Image | Failure generate(m)
                match response {
                    Failure => { response.status }
                    Image => { response.data }
                }
            }

            misspelled fn (m: Map): Any {
                response generate(m)
                match response {
                    Failure => { response.statsu }
                    Image => { response.data }
                }
            }

            ::consumer ns
            ::t ::test

            Image ::t/Image
            Failure ::t/Failure

            imported fn (m: Map): Any {
                response ::t/generate(m)
                match response {
                    Failure => { response.status }
                    Image => { response.data }
                }
            }
        "#;

        let errors = compile_and_get_type_errors(source);
        assert!(errors.is_empty(), "Should compile. Got: {:?}", errors);

        let warnings = compile_and_get_warnings(source);
        assert_eq!(
            unknown_fields(&warnings),
            vec![("Failure".to_string(), "statsu".to_string())],
            "Only the misspelled read should warn, against its arm's type. Got: {:?}",
            warnings
        );
    }

    // A type arm narrows a built-in member of a union as it does a declared
    // one. Top-level code reports every mismatch, so each use below was a
    // false error while the name kept its whole union inside the arm.
    #[test]
    fn test_type_arm_narrows_built_in_union_members() {
        let source = r#"
            ::test ns

            i: Int | Str 5
            from-int match i {
                Int => { add(i, 1) }
                Str => { uppercase(i) }
            }

            d: Dec | Str 2.5
            from-dec match d {
                Dec => { round(d) }
                Str => { uppercase(d) }
            }

            b: Bool | Str true
            from-bool match b {
                Bool => { needs-bool(b) }
                Str => { uppercase(b) }
            }

            v: Vec<Int> | Str [1, 2]
            from-vec match v {
                Vec => { needs-vec(v) }
                Str => { uppercase(v) }
            }

            // A Map literal is known as its record, so take a call's Map.
            m: Map<Str, Int> | Str make-map()
            from-map match m {
                Map => { needs-map(m) }
                Str => { uppercase(m) }
            }

            y: Bytes | Str "raw"
            from-bytes match y {
                Bytes => { needs-bytes(y) }
                Str => { uppercase(y) }
            }

            n: Int | Null 4
            from-null match n {
                Null => { 0 }
                Int => { needs-int(n) }
            }

            o: Int? 4
            from-optional match o {
                Int => { needs-int(o) }
                Null => { 0 }
            }

            make-map fn (): Map<Str, Int> { {a: 1} }
            needs-int fn (x: Int): Int { x }
            needs-bool fn (x: Bool): Bool { x }
            needs-vec fn (x: Vec<Int>): Vec<Int> { x }
            needs-map fn (x: Map<Str, Int>): Map<Str, Int> { x }
            needs-bytes fn (x: Bytes): Bytes { x }
        "#;
        assert_eq!(call_errors(source), Vec::<String>::new());
    }

    // Each arm holds its own member, and nothing wider or narrower: a use
    // that only another member allows is still an error.
    #[test]
    fn test_type_arm_reports_a_use_its_member_does_not_allow() {
        let source = r#"
            ::test ns

            i: Int | Str 5
            swapped match i {
                Int => { uppercase(i) }
                Str => { add(i, 1) }
            }
        "#;
        let errors = call_errors(source);
        assert_eq!(errors.len(), 2, "{errors:?}");
        assert!(
            errors[0].contains("'uppercase'") && errors[0].contains("got Int"),
            "{errors:?}"
        );
        assert!(
            errors[1].contains("'add'") && errors[1].contains("got Str"),
            "{errors:?}"
        );

        // An arm naming no member of the union tells nothing, so the name
        // keeps its declared type there.
        let unrelated = r#"
            ::test ns

            i: Int | Str 5
            never match i {
                Dec => { add(i, 1) }
                _ => { 0 }
            }
        "#;
        let errors = call_errors(unrelated);
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("got Int | Str"), "{errors:?}");
    }

    // With more than two members, a union arm holds the members it names
    // and the default arm the ones no earlier arm took.
    #[test]
    fn test_union_and_default_arms_hold_the_remaining_members() {
        let source = r#"
            ::test ns

            w: Int | Dec | Str | Bool 2.5

            three-arms match w {
                Int => { needs-int(w) }
                Dec => { round(w) }
                Str => { uppercase(w) }
                Bool => { needs-bool(w) }
            }

            union-arm match w {
                Int | Dec => { add(w, 1) }
                Str => { uppercase(w) }
                Bool => { needs-bool(w) }
            }

            rest-is-numbers match w {
                Str => { uppercase(w) }
                Bool => { needs-bool(w) }
                _ => { add(w, 1) }
            }

            rest-is-one match w {
                Int | Dec => { add(w, 1) }
                Bool => { needs-bool(w) }
                _ => { uppercase(w) }
            }

            o: Int? 4
            rest-after-null match o {
                null => { 0 }
                _ => { needs-int(o) }
            }

            level: "low" | "high" | Int "low"
            rest-after-values match level {
                "low" | "high" => { 0 }
                _ => { needs-int(level) }
            }

            needs-int fn (x: Int): Int { x }
            needs-bool fn (x: Bool): Bool { x }
        "#;
        assert_eq!(call_errors(source), Vec::<String>::new());

        // The default arm still holds every member left, so a use only one
        // of them allows is an error.
        let too_narrow = r#"
            ::test ns

            w: Int | Dec | Str 2.5
            rest match w {
                Int => { 0 }
                _ => { uppercase(w) }
            }
        "#;
        let errors = call_errors(too_narrow);
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("got Dec | Str"), "{errors:?}");

        // A value arm takes one value, not its type: the rest keeps `Int`.
        let value_arm = r#"
            ::test ns

            w: Int | Str 5
            rest match w {
                0 => { 0 }
                _ => { uppercase(w) }
            }
        "#;
        let errors = call_errors(value_arm);
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("got Int | Str"), "{errors:?}");

        // `match-all` runs every arm that matches, so its default arm
        // tells nothing about the arms before it.
        let match_all = r#"
            ::test ns

            w: Int | Str 5
            every match-all w {
                Int => { add(w, 1) }
                _ => { uppercase(w) }
            }
        "#;
        let errors = call_errors(match_all);
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(
            errors[0].contains("'uppercase'") && errors[0].contains("got Int | Str"),
            "{errors:?}"
        );
    }

    // A nested match, a match in a function body and a `fn match` narrow
    // as a top-level match does. A body reports a mismatch only when a
    // literal proves it, so the wrong uses here pass a literal.
    #[test]
    fn test_nested_and_function_level_matches_narrow_alike() {
        let source = r#"
            ::test ns

            outer: Int | Str | Bool 5
            inner: Dec | Str 2.5
            nested match outer {
                Int => {
                    match inner {
                        Dec => { add(outer, round(inner)) }
                        Str => { concat(inner, Str(outer)) }
                    }
                }
                _ => {
                    match outer {
                        Str => { uppercase(outer) }
                        Bool => { needs-bool(outer) }
                    }
                }
            }

            in-body fn (x: Int | Str): Any {
                match x {
                    Int => { add(x, 1) }
                    Str => { uppercase(x) }
                }
            }

            as-flow fn match (x: Int | Str | Null): Any {
                Int => { add(x, 1) }
                Str => { uppercase(x) }
                _ => { x }
            }

            bound fn (x: Int | Str): Any {
                match x {
                    Int (n) => { add(n, 1) }
                    Str (s) => { uppercase(s) }
                }
            }

            needs-bool fn (x: Bool): Bool { x }
        "#;
        assert_eq!(call_errors(source), Vec::<String>::new());

        // Inside the arms of an outer match the inner one still reports.
        let wrong = r#"
            ::test ns

            outer: Int | Str | Bool 5
            nested match outer {
                Int => { 0 }
                _ => {
                    match outer {
                        Str => { add(outer, 1) }
                        Bool => { uppercase(outer) }
                    }
                }
            }
        "#;
        let errors = call_errors(wrong);
        assert_eq!(errors.len(), 2, "{errors:?}");
        assert!(errors[0].contains("got Str"), "{errors:?}");
        assert!(errors[1].contains("got Bool"), "{errors:?}");
    }

    // A pipe stage takes the piped value as its first argument, so its arity
    // counts one more. A call written inside the stage's arguments is not
    // piped and counts only its own.
    #[test]
    fn test_call_in_pipe_stage_argument_counts_its_own_arguments() {
        let source = r#"
            ::test ns

            Activity type { paid: Bool, role: Str }
            Other type { x: Int }
            Pair type { a: Map, b: Map }
            Pair type fn (a: Map, b: Map): Pair { Pair({a: a, b: b}) }

            activity-of fn (m: Map): Activity { Activity(m) }
            activity-of fn (m: Map, n: Int): Other { Other({x: n}) }
            keep fn (m: Map): Map { m }

            stage fn (m: Map): Bool { m |> activity-of().paid }
            stage-misspelled fn (m: Map): Bool { m |> activity-of().payed }
            stage-overload fn (m: Map): Int { m |> activity-of(1).x }
            in-local-stage fn (m: Map, f: Fn): Any { m |> f(activity-of(m).role) }
            in-ctor-stage fn (m: Map): Pair { m |> Pair(keep(m)) }
        "#;

        let errors = compile_and_get_type_errors(source);
        assert!(errors.is_empty(), "Should compile. Got: {:?}", errors);

        let warnings = compile_and_get_warnings(source);
        assert_eq!(
            unknown_fields(&warnings),
            vec![("Activity".to_string(), "payed".to_string())],
            "Only the misspelled stage read should warn. Got: {:?}",
            warnings
        );
    }

    #[test]
    fn test_runtime_metadata_fields_warn_as_unknown_fields() {
        let source = r#"
            ::test ns

            Point type { x: Int, y: Int }

            p Point({x: 1, y: 2})
            tag p.$type
            payload p.$val
        "#;

        let errors = compile_and_get_type_errors(source);
        assert!(
            errors.is_empty(),
            "Unknown field access remains a warning. Got: {:?}",
            errors
        );

        let warnings = compile_and_get_warnings(source);
        assert!(
            ["$type", "$val"]
                .iter()
                .all(|expected| warnings.iter().any(|warning| {
                    matches!(
                        warning,
                        CompilerError::UnknownField { field_name, .. } if field_name == expected
                    )
                })),
            "Runtime metadata names should be ordinary unknown fields. Got: {:?}",
            warnings
        );
    }

    #[test]
    fn test_enum_variant_constructor_is_not_unknown_field() {
        let source = r#"
            ::test ns

            Status enum {
                Pending,
                Active,
                Closed
            }

            active Status.Active
            pending Status.Pending
        "#;

        let errors = compile_and_get_type_errors(source);
        assert!(
            errors.is_empty(),
            "Enum variant constructor access should compile. Got: {:?}",
            errors
        );

        let warnings = compile_and_get_warnings(source);
        assert!(
            warnings.is_empty(),
            "Enum variant constructors should not warn. Got: {:?}",
            warnings
        );
    }

    #[test]
    fn test_enum_variant_constructor_survives_homonym_struct() {
        let source = r#"
            ::other ns

            Status type { code: Int }
            status Status({code: 200})

            ::test ns

            Status enum {
                Pending,
                Active,
                Closed
            }

            active Status.Active
            pending Status.Pending
        "#;

        let errors = compile_and_get_type_errors(source);
        assert!(
            errors.is_empty(),
            "Enum variant access should compile despite homonym struct. Got: {:?}",
            errors
        );

        let warnings = compile_and_get_warnings(source);
        assert!(
            warnings.is_empty(),
            "Homonym struct should not make enum variants warn. Got: {:?}",
            warnings
        );
    }

    #[test]
    fn test_struct_field_still_warns_after_enum_homonym() {
        let source = r#"
            ::enum_ns ns

            Status enum {
                Active
            }

            ::struct_ns ns

            Status type { code: Int }
            status Status({code: 200})
            value status.Active
        "#;

        let errors = compile_and_get_type_errors(source);
        assert!(
            errors.is_empty(),
            "Unknown field rollout should not fail compilation. Got: {:?}",
            errors
        );

        let warnings = compile_and_get_warnings(source);
        assert!(
            has_error_type(&warnings, |e| matches!(
                e,
                CompilerError::UnknownField {
                    field_name,
                    ..
                } if field_name == "Active"
            )),
            "Expected struct Status.Active to remain an unknown field. Got: {:?}",
            warnings
        );
    }

    fn unknown_fields(warnings: &[CompilerError]) -> Vec<(String, String)> {
        warnings
            .iter()
            .filter_map(|w| match w {
                CompilerError::UnknownField {
                    type_name,
                    field_name,
                    ..
                } => Some((type_name.clone(), field_name.clone())),
                _ => None,
            })
            .collect()
    }

    /// The unknown-field warnings of `files` compiled in the order given.
    fn unknown_fields_of(files: &[(&str, &str)]) -> Vec<(String, String)> {
        let (errors, warnings) = compile_files(files);
        assert!(errors.is_empty(), "Should compile. Got: {:?}", errors);
        unknown_fields(&warnings)
    }

    // A top-level annotation means what its own namespace reads it as,
    // wherever the variable is used from. Two namespaces each declare a
    // `Config`; which one the program loads last must not matter.
    #[test]
    fn test_annotations_resolve_in_their_namespace_in_any_file_order() {
        let models = (
            "models.hot",
            "::cor::models::v1 ns\nConfig type { port: Int }\n",
        );
        let other = ("other.hot", "::cor::other ns\nConfig type { host: Str }\n");
        // Through a namespace alias, a var import of the type, and the
        // namespace's own type of that name.
        let aliased = (
            "x.hot",
            "::cor::x ns\n::m ::cor::models::v1\ncfg: ::m/Config ::m/Config({port: 80})\n",
        );
        let imported = (
            "x.hot",
            "::cor::x ns\nConfig ::cor::models::v1/Config\ncfg: Config Config({port: 80})\n",
        );
        let own = (
            "x.hot",
            "::cor::x ns\nConfig type { port: Int }\ncfg: Config Config({port: 80})\n",
        );
        // Through an alias again, with the value a plain call.
        let called = (
            "x.hot",
            "::cor::x ns\n::m ::cor::models::v1\nmake fn (): ::m/Config { ::m/Config({port: 80}) }\ncfg: ::m/Config make()\n",
        );
        let reads = (
            "y.hot",
            "::cor::y ns\nc ::cor::x/cfg\np c.port\nread-port fn (): Int { c.port }\n",
        );
        let misreads = ("y.hot", "::cor::y ns\nc ::cor::x/cfg\nh c.host\n");

        for declares in [aliased, imported, own, called] {
            for order in [
                [models, other, declares, reads],
                [other, models, declares, reads],
                [declares, reads, models, other],
                [reads, declares, other, models],
            ] {
                assert_eq!(
                    unknown_fields_of(&order),
                    Vec::<(String, String)>::new(),
                    "`port` is a field of the `Config` that `{}` names, in the order {:?}",
                    declares.1,
                    order.map(|(path, _)| path)
                );
            }
            // The other namespace's `Config` has `host`. This one doesn't,
            // in either order.
            for order in [
                [models, other, declares, misreads],
                [other, models, declares, misreads],
            ] {
                assert_eq!(
                    unknown_fields_of(&order),
                    vec![("Config".to_string(), "host".to_string())],
                    "`host` is no field of the `Config` that `{}` names, in the order {:?}",
                    declares.1,
                    order.map(|(path, _)| path)
                );
            }
        }
    }

    fn duplicate_core_names(warnings: &[CompilerError]) -> Vec<(String, String, String)> {
        warnings
            .iter()
            .filter_map(|w| match w {
                CompilerError::DuplicateCoreName {
                    name,
                    shadowed,
                    winner,
                    ..
                } => Some((name.clone(), shadowed.clone(), winner.clone())),
                _ => None,
            })
            .collect()
    }

    // hot-std declares a core struct `Next { value, done }` (`::hot::iter`).
    // A project core enum of the same name overrides it at runtime (the last
    // core declaration wins), so the checker must read `Next` as the enum too,
    // and say that hot-std's `Next` is shadowed.
    #[test]
    fn test_project_core_enum_overriding_hot_std_type_resolves_as_enum() {
        let source = r#"
            ::a ns

            Ask meta {core: true} type { step: Str }
            Next meta {core: true} enum { Open(Ask), NotYet, Done(Str) }

            ::b ns

            wait fn (): Next { Next.NotYet }
            is-not-yet fn (n: Next): Bool { eq(n, Next.NotYet) }
            open-map fn (): Next { Next.Open({step: "review"}) }
            done fn (): Next { Next.Done("ok") }
        "#;

        let errors = compile_and_get_type_errors(source);
        assert!(errors.is_empty(), "Should compile. Got: {:?}", errors);

        let warnings = compile_and_get_warnings(source);
        assert_eq!(
            unknown_fields(&warnings),
            vec![],
            "The overriding enum's variants should not warn. Got: {:?}",
            warnings
        );
        assert_eq!(
            duplicate_core_names(&warnings),
            vec![(
                "Next".to_string(),
                "::hot::iter".to_string(),
                "::a".to_string()
            )],
            "Overriding hot-std's core Next should warn. Got: {:?}",
            warnings
        );
    }

    #[test]
    fn test_named_args_reach_project_core_enum_over_hot_std_homonym() {
        let source = r#"
            ::a ns

            Ask meta {core: true} type { step: Str }
            Next meta {core: true} enum { Open(Ask), NotYet, Done(Str) }

            ::b ns

            open-named fn (): Next { Next.Open(step: "review") }
        "#;

        let errors = compile_and_get_type_errors(source);
        assert!(
            errors.is_empty(),
            "Named arguments should reach the project's core enum. Got: {:?}",
            errors
        );

        let warnings = compile_and_get_warnings(source);
        assert_eq!(
            unknown_fields(&warnings),
            vec![],
            "Named variant construction should not warn. Got: {:?}",
            warnings
        );
    }

    #[test]
    fn test_core_type_declared_in_two_namespaces_warns() {
        let source = r#"
            ::first ns

            Verdict meta {core: true} type { ok: Bool }

            ::second ns

            Verdict meta {core: true} enum { Pass, Fail }

            ::third ns

            pass fn (): Verdict { Verdict.Pass }
        "#;

        let errors = compile_and_get_type_errors(source);
        assert!(errors.is_empty(), "Should compile. Got: {:?}", errors);

        let warnings = compile_and_get_warnings(source);
        assert_eq!(
            duplicate_core_names(&warnings),
            vec![(
                "Verdict".to_string(),
                "::first".to_string(),
                "::second".to_string()
            )],
            "A second core Verdict should warn. Got: {:?}",
            warnings
        );
        assert_eq!(
            unknown_fields(&warnings),
            vec![],
            "The last core Verdict is the one used. Got: {:?}",
            warnings
        );
    }

    #[test]
    fn test_single_core_type_does_not_warn_duplicate() {
        let source = r#"
            ::first ns

            Phase meta {core: true} enum { Draft, Final }

            ::second ns

            Phase enum { Open, Closed }
            open fn (): Phase { Phase.Open }
        "#;

        let warnings = compile_and_get_warnings(source);
        assert_eq!(
            duplicate_core_names(&warnings),
            vec![],
            "A non-core homonym is not a duplicate core name. Got: {:?}",
            warnings
        );
    }

    // `capture` returns `{match, groups}`, or null when nothing matches. An
    // untyped binding takes the type the callee declares.
    #[test]
    fn test_regex_capture_is_declared_as_a_nullable_map() {
        let as_map = r#"
            ::test ns

            keep fn (found: Map?): Any { found }

            found ::hot::regex/capture("user@domain", "(\\w+)@(\\w+)")
            kept keep(found)
        "#;
        let errors = compile_and_get_type_errors(as_map);
        assert!(
            errors.is_empty(),
            "A nullable Map parameter takes `capture`'s result. Got: {:?}",
            errors
        );

        let as_str = r#"
            ::test ns

            shout fn (text: Str): Str { uppercase(text) }

            found ::hot::regex/capture("user@domain", "(\\w+)@(\\w+)")
            loud shout(found)
        "#;
        let errors = compile_and_get_type_errors(as_str);
        assert!(
            errors
                .iter()
                .any(|error| matches!(error, CompilerError::TypeMismatch { .. })),
            "A Str parameter doesn't take `capture`'s result. Got: {:?}",
            errors
        );
    }

    /// The type mismatches and arity mismatches a source reports, as text.
    fn call_errors(source: &str) -> Vec<String> {
        compile_and_get_type_errors(source)
            .iter()
            .filter(|error| {
                matches!(
                    error,
                    CompilerError::TypeMismatch { .. } | CompilerError::ArityMismatch { .. }
                )
            })
            .map(ToString::to_string)
            .collect()
    }

    // A name a namespace binds is what its calls run, whatever core function
    // shares the name: checked against the namespace's own function in a
    // direct call, a pipe, as a value and from inside a body.
    #[test]
    fn test_namespace_function_named_like_a_core_one_is_checked_as_itself() {
        let source = r#"
            ::test ns

            add fn (a: Str, b: Str): Str { `${a}+${b}` }
            sub fn (a: Str): Str { a }
            concat fn (a: Int): Int { a }
            is-int fn (a: Int, b: Int): Bool { true }
            assert-eq fn (a: Int): Int { a }
            if fn (a: Int): Int { a }
            mul fn (a: Str, b: Str): Str { a }
            length fn (a: Int): Int { a }

            direct-add add("x", "y")
            direct-sub sub("x")
            direct-concat concat(5)
            direct-is-int is-int(1, 2)
            direct-assert-eq assert-eq(7)
            direct-if if(9)
            direct-mul mul("x", "y")
            direct-length length(3)
            piped "p" |> add("q")
            piped-sub "p" |> sub()
            as-value map(["a", "b"], sub)
            in-literal {total: add("x", "y")}

            in-body fn (): Str {
                first add("x", "y")
                second "p" |> add("q")
                held add
                held("x", "y")
            }
        "#;
        assert_eq!(call_errors(source), Vec::<String>::new());
    }

    // At an argument count the namespace's function declares, it is the
    // only one checked against: a call it refuses is an error even where
    // the core function would take it.
    #[test]
    fn test_namespace_function_named_like_a_core_one_still_reports() {
        let source = r#"
            ::test ns

            add fn (a: Str, b: Str): Str { a }

            wrong-type add(1, "y")
            wrong-both add(1, 2)
            wrong-pipe "p" |> add(2)

            in-body fn (): Str { add("x", 2) }
        "#;
        let errors = call_errors(source);
        assert_eq!(errors.len(), 5, "{errors:?}");
        assert!(
            errors[0].contains("'add' argument 1: expected Str, got Int"),
            "{errors:?}"
        );
        assert!(
            errors[1].contains("'add' argument 1: expected Str, got Int")
                && errors[2].contains("'add' argument 2: expected Str, got Int"),
            "{errors:?}"
        );
        assert!(
            errors[3].contains("'add' argument 2: expected Str, got Int"),
            "{errors:?}"
        );
        assert!(
            errors[4].contains("'add' argument 2: expected Str, got Int"),
            "{errors:?}"
        );
    }

    // A function a namespace defines takes its name for the whole namespace,
    // at every argument count and wherever it is written. A count it doesn't
    // declare is an arity error, not a call of the core function.
    #[test]
    fn test_namespace_function_shadows_the_core_one_at_every_count() {
        let source = r#"
            ::test ns

            before fn (): Any { uppercase("x") }

            add fn (a: Str, b: Str): Str { a }
            sub fn (a: Str): Str { a }
            if fn (a: Int): Int { a }
            mul fn (a: Str, b: Str): Str { a }
            length fn (a: Int, b: Int): Int { a }
            uppercase fn (a: Int, b: Int): Int { a }

            three add(1, 2, 3)
            two sub(5, 3)
            core-if if(true, 1, 2)
            core-mul mul(2, 3, 4)
            piped 1 |> add(2, 3)
            one length("abc")

            in-body fn (): Any { add(1, 2, 3) }
        "#;
        let errors = call_errors(source);
        let expected = [
            "'uppercase' expects 2 arguments, but 1 were provided",
            "'add' expects 2 arguments, but 3 were provided",
            "'sub' expects 1 arguments, but 2 were provided",
            "'if' expects 1 arguments, but 3 were provided",
            "'mul' expects 2 arguments, but 3 were provided",
            "'add' expects 2 arguments, but 3 were provided",
            "'length' expects 2 arguments, but 1 were provided",
            "'add' expects 2 arguments, but 3 were provided",
        ];
        assert_eq!(errors.len(), expected.len(), "{errors:?}");
        for (error, expected) in errors.iter().zip(expected) {
            assert!(error.contains(expected), "{expected}: {errors:?}");
        }
    }

    // The core function stays reachable by its path. A rest parameter and a
    // spread reach the namespace's function at any count, so they are
    // checked against it alone.
    #[test]
    fn test_shadowed_core_function_is_reached_by_its_path() {
        let source = r#"
            ::test ns
            ::m ::hot::math

            add fn (a: Str, b: Str): Str { a }
            concat fn (...parts: Int): Int { 0 }

            by-path ::hot::math/add(1, 2, 3)
            by-alias ::m/add(1, 2)
            strs ["a", "b"]
            spread add(...strs)
            none concat()
            many concat(1, 2, 3)
        "#;
        assert_eq!(call_errors(source), Vec::<String>::new());

        let wrong = r#"
            ::test ns

            concat fn (...parts: Int): Int { 0 }

            strs concat("a", "b")
        "#;
        let errors = call_errors(wrong);
        assert_eq!(errors.len(), 2, "{errors:?}");
        assert!(
            errors
                .iter()
                .all(|e| e.contains("'concat' argument") && e.contains("expected Int, got Str")),
            "Checked against the namespace's `concat`, not the core one. Got: {errors:?}"
        );
    }

    // A namespace split across files is one namespace: a function one file
    // defines shadows the core function in the other, whichever loads first.
    #[test]
    fn test_shadowing_spans_the_files_of_a_namespace() {
        let defines = (
            "defines.hot",
            "::split ns\nadd fn (a: Str, b: Str): Str { a }\n",
        );
        let calls = (
            "calls.hot",
            "::split ns\nsum add(1, 2, 3)\njoined add(\"x\", \"y\")\n",
        );
        for order in [[defines, calls], [calls, defines]] {
            let errors: Vec<String> = compile_files_and_get_errors(&order)
                .iter()
                .map(ToString::to_string)
                .collect();
            assert_eq!(errors.len(), 1, "{errors:?}");
            assert!(
                errors[0].contains("'add' expects 2 arguments, but 3 were provided"),
                "{errors:?}"
            );
        }
    }

    // Where no namespace binds the name, a bare call still reaches the
    // core function and its built-in signature.
    #[test]
    fn test_core_function_is_checked_where_nothing_shadows_it() {
        let source = r#"
            ::lib ns
            add fn (a: Str, b: Str): Str { a }

            ::test ns
            sum: Int add(1, 2)
            wrong add("x", "y")
            few sub()
        "#;
        let errors = call_errors(source);
        assert_eq!(errors.len(), 3, "{errors:?}");
        assert!(errors[0].contains("expected Int, got Str"), "{errors:?}");
        assert!(errors[1].contains("expected Int, got Str"), "{errors:?}");
        assert!(
            errors[2].contains("'sub' expects at least 1 arguments"),
            "{errors:?}"
        );
    }

    // From another namespace the function is reached by its path, through a
    // namespace alias, or through a var import under any name, the name of
    // a core function included.
    #[test]
    fn test_imported_function_named_like_a_core_one_is_checked_as_itself() {
        let source = r#"
            ::lib ns
            add fn (a: Str, b: Str): Str { a }
            length fn (a: Int): Int { a }

            ::test ns
            ::l ::lib
            plus ::lib/add
            add ::l/add
            length ::lib/length

            by-path ::lib/add("x", "y")
            by-alias ::l/add("x", "y")
            by-import plus("x", "y")
            by-core-name add("x", "y")
            piped "x" |> add("y")
            other-core-name length(3)
            as-value map(["a"], add(%, "b"))

            in-body fn (): Str {
                first add("x", "y")
                second "x" |> add("y")
                third length(3)
                plus("x", "y")
            }
        "#;
        assert_eq!(call_errors(source), Vec::<String>::new());

        let wrong = r#"
            ::lib ns
            add fn (a: Str, b: Str): Str { a }

            ::test ns
            ::l ::lib
            plus ::lib/add
            add ::l/add

            by-alias ::l/add(1, 2)
            by-import plus("x")
            by-core-name add(1, 2)
            by-core-arity add("x", "y", "z")

            in-body fn (): Str { add("x", 2) }
        "#;
        let errors = call_errors(wrong);
        assert_eq!(errors.len(), 7, "{errors:?}");
        assert!(
            errors.iter().all(|e| !e.contains("expected Int")),
            "No call is checked against core `add`. Got: {errors:?}"
        );
        assert!(
            errors[2].contains("'plus' expects 2 arguments, but 1 were provided"),
            "{errors:?}"
        );
        assert!(
            errors[5].contains("'add' expects 2 arguments, but 3 were provided"),
            "{errors:?}"
        );
    }

    // A core function a project declares is the one every bare call
    // reaches, so hot-std's built-in signature for the name steps aside.
    #[test]
    fn test_project_core_function_named_like_a_built_in_is_checked_as_itself() {
        let source = r#"
            ::lib ns
            concat meta {core: true} fn (a: Int): Int { a }

            ::test ns
            one concat(5)
        "#;
        assert_eq!(call_errors(source), Vec::<String>::new());
    }

    fn mismatches(source: &str) -> Vec<String> {
        compile_and_get_type_errors(source)
            .iter()
            .filter(|error| matches!(error, CompilerError::TypeMismatch { .. }))
            .map(ToString::to_string)
            .collect()
    }

    // An alias means what it means where it's declared, wherever it's used.
    #[test]
    fn test_aliases_resolve_in_their_own_namespace() {
        let aliases = r#"
            ::money ns
            Money type Dec
            Cost type Money
            Costs type Vec<Money>?
            Early type Later
            Later type Dec
            Looped type Vec<Looped>?

            ::test ns
            Money type Str
            ::m ::money
            spend fn (x: ::m/Cost): ::m/Cost { x }
            spend-all fn (x: ::m/Costs): ::m/Costs { x }
            spend-early fn (x: ::m/Early): ::m/Early { x }
            spend-looped fn (x: ::m/Looped): ::m/Looped { x }
            a spend(::m/Money(5.0))
            b spend-all([::m/Money(5.0)])
            c spend-early(::m/Later(5.0))
            d spend-looped([[]])
        "#;
        assert_eq!(mismatches(aliases), Vec::<String>::new());

        let wrong = r#"
            ::money ns
            Money type Dec
            Cost type Money

            ::test ns
            Money type Str
            ::m ::money
            spend fn (x: ::m/Cost): ::m/Cost { x }
            a spend("five")
        "#;
        assert_eq!(mismatches(wrong).len(), 1);
    }

    #[test]
    fn test_inline_refinements_resolve_inside_generics() {
        let source = r#"
            ::money ns
            Money type Dec

            ::test ns
            ::m ::money
            keep fn (x: Result<::m/Money> where is-ok(%)): Bool { true }
            all fn (x: Vec<::m/Money> where gt(length(%), 0)): Bool { true }
            a keep(Ok(::m/Money(5.0)))
            b all([::m/Money(5.0)])
        "#;
        assert_eq!(mismatches(source), Vec::<String>::new());
    }

    // Function bodies may each declare their own type of one name.
    #[test]
    fn test_local_aliases_of_one_name_stay_apart() {
        let source = r#"
            ::test ns
            first fn (): Dec {
                Local type Dec
                Local(5.0)
            }
            second fn (): Str {
                Local type Str
                Local("five")
            }
        "#;
        assert_eq!(mismatches(source), Vec::<String>::new());
    }

    // A deep assignment to a type's name imports nothing over it.
    #[test]
    fn test_deep_assignments_leave_aliases_alone() {
        let source = r#"
            ::test ns
            Money type Dec
            Money.rate ::hot::math/abs
            pay fn (x: Money where gt(%, 0)): Money { x }
            a pay("nope")
        "#;
        let errors = mismatches(source);
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(!errors[0].contains("abs"), "{errors:?}");
    }

    // A core type declared in two hot-std namespaces resolves by load order,
    // so only deliberate pairs may exist: `::hot::exec` re-declares `run`'s
    // `Failure` and `Cancellation` as its context-aware forms.
    #[test]
    fn test_hot_std_core_types_are_declared_once() {
        use hot::lang::compiler::core_registry::CoreVariableRegistry;
        use std::collections::{BTreeMap, BTreeSet};

        let program = build_program_with_hot_std(parser::parse_hot("::test ns").unwrap());
        let mut declared: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for (ns_path, namespace) in &program.namespaces {
            for (var, value) in &namespace.scope.vars {
                if matches!(value, hot::lang::ast::Value::TypeDef(_))
                    && CoreVariableRegistry::has_core_metadata(var)
                {
                    declared
                        .entry(var.sym.name().to_string())
                        .or_default()
                        .insert(ns_path.to_string());
                }
            }
        }
        let duplicated: Vec<&str> = declared
            .iter()
            .filter(|(_, namespaces)| namespaces.len() > 1)
            .map(|(name, _)| name.as_str())
            .collect();
        assert_eq!(
            duplicated,
            vec!["Cancellation", "Failure"],
            "hot-std core types declared in more than one namespace: {:?}",
            declared
        );
    }

    #[test]
    fn test_core_enum_variant_from_other_namespace_is_not_unknown_field() {
        let source = r#"
            ::a ns

            Ask meta {core: true} type { step: Str }
            Then meta {core: true} enum { Open(Ask), NotYet, Done(Str) }

            ::b ns

            wait fn (): Then { Then.NotYet }
            open-named fn (): Then { Then.Open(step: "review") }
            open-map fn (): Then { Then.Open({step: "review"}) }
        "#;

        let errors = compile_and_get_type_errors(source);
        assert!(errors.is_empty(), "Should compile. Got: {:?}", errors);

        let warnings = compile_and_get_warnings(source);
        assert!(
            warnings.is_empty(),
            "Core enum variants should not warn. Got: {:?}",
            warnings
        );
    }

    #[test]
    fn test_match_arm_exposes_variant_payload_fields() {
        let source = r#"
            ::a ns

            Ask meta {core: true} type { step: Str }
            Then meta {core: true} enum { Open(Ask), NotYet, Done(Str) }

            Gate type { level: Int }
            Check enum { Pass(Gate), Skip }

            local-level fn (c: Check): Int {
                match c {
                    Check.Pass => { c.level }
                    _ => { 0 }
                }
            }

            ::b ns

            opens fn (n: Then, step: Str): Bool {
                match n {
                    Then.Open => { eq(n.step, step) }
                    _ => { false }
                }
            }
        "#;

        let errors = compile_and_get_type_errors(source);
        assert!(errors.is_empty(), "Should compile. Got: {:?}", errors);

        let warnings = compile_and_get_warnings(source);
        assert!(
            warnings.is_empty(),
            "Payload fields inside a variant arm should resolve. Got: {:?}",
            warnings
        );
    }

    #[test]
    fn test_match_arm_misspelled_payload_field_still_warns() {
        let source = r#"
            ::a ns

            Ask meta {core: true} type { step: Str }
            Then meta {core: true} enum { Open(Ask), NotYet, Done(Str) }

            Gate type { level: Int }
            Check enum { Pass(Gate), Skip }

            local-level fn (c: Check): Int {
                match c {
                    Check.Pass => { c.levle }
                    _ => { 0 }
                }
            }

            ::b ns

            opens fn (n: Then, step: Str): Bool {
                match n {
                    Then.Open => { eq(n.stepp, step) }
                    _ => { false }
                }
            }
        "#;

        let errors = compile_and_get_type_errors(source);
        assert!(errors.is_empty(), "Should compile. Got: {:?}", errors);

        let warnings = compile_and_get_warnings(source);
        let mut found = unknown_fields(&warnings);
        found.sort();
        assert_eq!(
            found,
            vec![
                ("Ask".to_string(), "stepp".to_string()),
                ("Gate".to_string(), "levle".to_string()),
            ],
            "Misspelled payload fields should warn against the payload type. Got: {:?}",
            warnings
        );
    }

    // The arm's binding holds the payload at run time, as the subject does,
    // so it is checked against the payload type too.
    #[test]
    fn test_match_arm_binding_holds_variant_payload() {
        let source = r#"
            ::a ns

            Gate type { level: Int }
            Check enum { Pass(Gate), Skip }

            level fn (c: Check): Int {
                match c {
                    Check.Pass (g) => { g.level }
                    _ => { 0 }
                }
            }

            misspelled fn (c: Check): Int {
                match c {
                    Check.Pass (g) => { g.levle }
                    _ => { 0 }
                }
            }
        "#;

        let errors = compile_and_get_type_errors(source);
        assert!(errors.is_empty(), "Should compile. Got: {:?}", errors);

        let warnings = compile_and_get_warnings(source);
        assert_eq!(
            unknown_fields(&warnings),
            vec![("Gate".to_string(), "levle".to_string())],
            "The binding should be checked against the payload type. Got: {:?}",
            warnings
        );
    }

    #[test]
    fn test_explicit_map_annotation_keeps_dynamic_field_access() {
        let source = r#"
            ::test ns

            m: Map {a: 1}
            value m.b
        "#;

        let errors = compile_and_get_type_errors(source);
        assert!(errors.is_empty(), "Map access should compile: {:?}", errors);

        let warnings = compile_and_get_warnings(source);
        assert!(
            warnings.is_empty(),
            "Explicit Map access should remain dynamic. Got: {:?}",
            warnings
        );
    }

    #[test]
    fn test_known_fields_survive_local_var_alias() {
        let source = r#"
            ::test ns

            A type { a: Int }

            m {a: 1, b: 2}
            alias m
            x: A alias
            value x.b
        "#;

        let errors = compile_and_get_type_errors(source);
        assert!(
            errors.is_empty(),
            "Local var alias should preserve known fields. Got: {:?}",
            errors
        );

        let warnings = compile_and_get_warnings(source);
        assert!(
            warnings.is_empty(),
            "Local var alias should not warn for preserved b. Got: {:?}",
            warnings
        );
    }

    #[test]
    fn test_known_fields_survive_namespace_var_import_and_alias_resolution() {
        let source = r#"
            ::producer ns

            A type { a: Int }
            m {a: 1, b: 2}

            ::consumer ns
            ::p ::producer

            A ::p/A
            imported ::p/m
            x: A imported
            value x.b
        "#;

        let errors = compile_and_get_type_errors(source);
        assert!(
            errors.is_empty(),
            "Namespace var import through alias should preserve known fields. Got: {:?}",
            errors
        );

        let warnings = compile_and_get_warnings(source);
        assert!(
            warnings.is_empty(),
            "Namespace var import through alias should not warn for b. Got: {:?}",
            warnings
        );
    }

    #[test]
    fn test_struct_fields_resolve_namespace_local_type_alias_before_homonym() {
        let source = r#"
            ::ai::session ns

            Session type { id: Str }
            Identity type { id: Str }

            ::other ns

            Session type { name: Str }

            ::ai::message ns

            Session ::ai::session/Session
            Identity ::ai::session/Identity

            Message type {
                session: Session,
                sender: Identity
            }

            sess Session({id: "chan-1"})
            user Identity({id: "U1"})
            m Message({session: sess, sender: user})
            value m.session.id
        "#;

        let errors = compile_and_get_type_errors(source);
        assert!(
            errors.is_empty(),
            "Namespace-local type aliases should resolve before homonym short names. Got: {:?}",
            errors
        );

        let warnings = compile_and_get_warnings(source);
        assert!(
            warnings.is_empty(),
            "Alias-resolved field access should not warn for m.session.id. Got: {:?}",
            warnings
        );
    }

    #[test]
    fn test_known_fields_survive_exported_same_namespace_alias() {
        let source = r#"
            ::producer ns

            A type { a: Int }
            m {a: 1, b: 2}
            exported m

            ::consumer ns
            ::p ::producer

            A ::p/A
            imported ::p/exported
            x: A imported
            value x.b
        "#;

        let errors = compile_and_get_type_errors(source);
        assert!(
            errors.is_empty(),
            "Exported same-namespace alias should preserve known fields. Got: {:?}",
            errors
        );

        let warnings = compile_and_get_warnings(source);
        assert!(
            warnings.is_empty(),
            "Exported same-namespace alias should not warn for b. Got: {:?}",
            warnings
        );
    }
}

#[cfg(test)]
mod integration_tests {
    use super::*;

    #[test]
    fn test_hot_std_type_compatibility() {
        let source = r#"
            ::test ns

            test_math fn (): Bool {
                x ::hot::math/add(1, 2)
                y ::hot::math/mul(x, 3)
                ::hot::cmp/eq(y, 9)
            }

            test_collections fn (): Vec<Str> {
                numbers [1, 2, 3, 4, 5]
                numbers
                |> ::hot::coll/map((n) { ::hot::type/Str(n) })
                |> ::hot::coll/filter((s) { ::hot::str/contains(s, "2") })
            }

            result1 test_math()
            result2 test_collections()
        "#;

        let errors = compile_and_get_type_errors(source);
        // Integration with hot-std should work correctly
        assert!(
            errors.is_empty(),
            "Integration with hot-std should not produce type errors"
        );
    }

    #[test]
    fn test_test_framework_compatibility() {
        let source = r#"
            ::test meta ["test"] ns

            test_assertions meta ["test"] fn () {
                ::hot::test/assert-eq(1, 1, "one equals one")
                ::hot::test/assert(true, "true is truthy")
                ::hot::test/assert-eq("hello", "hello")
            }
        "#;

        let errors = compile_and_get_type_errors(source);
        // Test framework usage should be type-safe
        assert!(
            errors.is_empty(),
            "Test framework usage should not produce type errors"
        );
    }

    /// A bare `%` placeholder that cannot find an enclosing `Fn`-typed
    /// parameter slot is an Option B compile error. The user must wrap
    /// the expression with `%(expr)` to opt into a first-class lambda.
    #[test]
    fn test_placeholder_with_no_fn_slot_errors() {
        let source = r#"
            ::test ns

            // `add` parameters are Int, not Fn — the `%` has nowhere
            // to bind and should produce a CallLibError on `%`.
            broken add(%, 1)
        "#;

        let errors = compile_and_get_type_errors(source);
        assert!(
            !errors.is_empty(),
            "Bare % outside any Fn slot should produce a compile error"
        );
        assert!(
            has_error_type(&errors, |e| matches!(
                e,
                CompilerError::CallLibError { func_name, .. } if func_name == "%"
            )),
            "Should contain a CallLibError for `%` placeholder. Got: {:?}",
            errors
        );
    }

    /// Wrapping the same expression with `%(expr)` makes it a legal
    /// first-class lambda value and the error goes away.
    #[test]
    fn test_placeholder_explicit_boundary_compiles() {
        let source = r#"
            ::test ns

            invoke fn (x: Int, f: Fn): Int { f(x) }

            sq %(::hot::math/mul(%, %))
            result invoke(4, sq)
        "#;

        let errors = compile_and_get_type_errors(source);
        assert!(
            errors.is_empty(),
            "%(expr) should compile cleanly. Got: {:?}",
            errors
        );
    }

    /// User-defined HOFs (anything with a `Fn`-typed parameter) should
    /// drive placeholder wrapping just like built-in HOFs do — there is
    /// no hardcoded list of HOF names anymore.
    #[test]
    fn test_placeholder_user_defined_hof_compiles() {
        let source = r#"
            ::test ns

            apply-twice fn (x: Int, f: Fn): Int { f(f(x)) }

            result apply-twice(3, ::hot::math/add(%, 2))
        "#;

        let errors = compile_and_get_type_errors(source);
        assert!(
            errors.is_empty(),
            "Placeholder inside a user-defined HOF should compile. Got: {:?}",
            errors
        );
    }

    /// An implicit `%` lambda may not contain another implicit `%` lambda:
    /// in `map(xs, filter(%, gt(%, 0)))` the two `%` would refer to
    /// different parameters.
    #[test]
    fn test_nested_implicit_placeholders_error() {
        for source in [
            r#"
            ::test ns

            nested map([[1, -2]], filter(%, gt(%, 0)))
            "#,
            r#"
            ::test ns

            piped [[1, -2]] |> map(filter(%, gt(%, 0)))
            "#,
            // A lambda written around the inner `%` doesn't separate them.
            r#"
            ::test ns

            grouped map([[1, -2]], apply(%, (g) { filter(g, gt(%, 0)) }))
            "#,
        ] {
            let errors = compile_and_get_type_errors(source);
            assert!(
                has_error_type(&errors, |e| matches!(
                    e,
                    CompilerError::NestedPlaceholder {
                        function,
                        parameter,
                        inner_function: Some(inner),
                        inner_location: Some(_),
                        ..
                    } if function == "map"
                        && parameter.as_deref() == Some("func")
                        && inner == "filter"
                )),
                "Expected a nested-placeholder error for {}. Got: {:?}",
                source,
                errors
            );
        }
    }

    /// Both placeholder errors name the file the `%` is in. Every file
    /// without an `ns` declaration shares the root namespace `::`, which a
    /// hot-std file creates first, so the namespace's own file is wrong.
    #[test]
    fn test_placeholder_errors_name_file_in_root_namespace() {
        let errors = compile_files_and_get_errors(&[(
            "probe/no-ns.hot",
            "nested map([[1, -2]], filter(%, gt(%, 0)))\nloose add(%, 1)\n",
        )]);
        assert_placeholder_errors_in(&errors, "probe/no-ns.hot", 1, (2, 11));
    }

    /// Same for a namespace whose code is split across several files.
    #[test]
    fn test_placeholder_errors_name_file_in_split_namespace() {
        let errors = compile_files_and_get_errors(&[
            ("probe/split-a.hot", "::probe::split ns\n\nfirst 1\n"),
            (
                "probe/split-b.hot",
                "::probe::split ns\n\nnested map([[1, -2]], filter(%, gt(%, 0)))\nloose add(%, 1)\n",
            ),
        ]);
        assert_placeholder_errors_in(&errors, "probe/split-b.hot", 3, (4, 11));
    }

    /// An unresolved name points at the name itself. A variable, a path's
    /// base and a call all used to take the position of the token after it.
    #[test]
    fn test_unresolved_names_point_at_the_name() {
        let errors = compile_files_and_get_errors(&[(
            "probe/names.hot",
            "::probe::names ns\n\nf fn (): Int {\n    add(missing-var, 1)\n}\n\ng fn (): Int {\n    missing-fn(1)\n}\n\nh fn (): Any {\n    missing-map.field\n}\n",
        )]);
        let at = |name: &str| {
            errors
                .iter()
                .find(|e| e.to_string().contains(name))
                .and_then(|e| e.location())
                .map(|l| (l.line, l.column, l.length))
        };
        assert_eq!(at("missing-var"), Some((4, 9, 11)), "errors: {errors:?}");
        assert_eq!(at("missing-fn"), Some((8, 5, 10)), "errors: {errors:?}");
        assert_eq!(at("missing-map"), Some((12, 5, 11)), "errors: {errors:?}");
    }

    /// An explicit inner function, `%(...)` or `(x) { ... }`, is allowed
    /// inside an implicit `%` lambda.
    #[test]
    fn test_explicit_inner_lambda_inside_placeholder_compiles() {
        let source = r#"
            ::test ns

            explicit-boundary map([[1, -2]], filter(%, %(gt(%, 0))))
            explicit-lambda map([[1, -2]], filter(%, (n) { gt(n, 0) }))
        "#;

        let errors = compile_and_get_type_errors(source);
        assert!(
            errors.is_empty(),
            "Explicit inner lambdas should compile. Got: {:?}",
            errors
        );
    }

    /// Single-level placeholders keep working, including a `%` that passes
    /// through calls with no `Fn` slot and pipe stages.
    #[test]
    fn test_single_level_placeholders_compile() {
        let source = r#"
            ::test ns

            items [{value: 3}, {value: 1}]
            counted length(filter([1, 5, 9], gt(%, 3)))
            sorted sort(map(items, %.value))
            doubled map([1, 2], add(%, %))
            emails [{active: true, email: "a@x"}] |> filter(%.active) |> map(%.email)
        "#;

        let errors = compile_and_get_type_errors(source);
        assert!(
            errors.is_empty(),
            "Single-level placeholders should compile. Got: {:?}",
            errors
        );
    }

    /// The code of a `where` constraint diagnostic, when `error` is one.
    fn constraint_code(error: &CompilerError) -> Option<&'static str> {
        match error {
            CompilerError::Constraint { code, .. } => Some(code),
            _ => None,
        }
    }

    fn has_constraint_code(errors: &[CompilerError], code: &str) -> bool {
        errors.iter().any(|e| constraint_code(e) == Some(code))
    }

    #[test]
    fn test_top_level_lambda_bound_to_a_core_function_name_warns() {
        let warnings = compile_and_get_warnings(
            r#"
            ::shadow ns

            ready true
            if (ready) { println("yes") }
        "#,
        );
        assert!(
            has_constraint_code(&warnings, "binding-shadows-function"),
            "`if (ready) {{ … }}` at namespace level binds `if`. Got: {:?}",
            warnings
        );

        // A definition, and a lambda under a name of its own, are fine.
        let warnings = compile_and_get_warnings(
            r#"
            ::shadow ns

            double fn (x: Int): Int { mul(x, 2) }
            triple (x) { mul(x, 3) }
            total add(double(1), triple(1))
        "#,
        );
        assert!(
            !has_constraint_code(&warnings, "binding-shadows-function"),
            "Got: {:?}",
            warnings
        );
    }

    #[test]
    fn test_a_function_without_a_name_warns() {
        for source in [
            "::unnamed ns\n\nfn (x: Int): Int { x }\n",
            "::unnamed ns\n\nn 1\nfn (x: Int): Int { x }\n",
            "::unnamed ns\n\nE enum { A, B }\nfn (s: Str): E { E.A }\n",
        ] {
            let warnings = compile_and_get_warnings(source);
            // `hot check` prints a warning that has a place.
            let placed = warnings.iter().any(|warning| {
                constraint_code(warning) == Some("unnamed-function")
                    && matches!(
                        warning,
                        CompilerError::Constraint {
                            location: Some(_),
                            ..
                        }
                    )
            });
            assert!(placed, "{source}{warnings:?}");
        }
        for source in [
            "::named ns\n\nf fn (x: Int): Int { x }\nfn (s: Str): Str { s }\n",
            "::named ns\n\nT type Int\nfn (s: Str): T { T(1) }\nfn (): T { T(2) }\n",
            "::named ns\n\nf fn (n: Int): Fn {\n    fn (x: Int): Int { add(x, n) }\n}\n",
        ] {
            let warnings = compile_and_get_warnings(source);
            assert!(warnings.is_empty(), "{source}{warnings:?}");
        }
    }

    #[test]
    fn test_overloads_that_take_the_same_warn() {
        let warned = |source: &str| {
            let warnings = compile_and_get_warnings(&format!("::twice ns\n\n{source}\n"));
            has_constraint_code(&warnings, "duplicate-overload")
        };
        // The name of the second one is missing.
        assert!(warned(
            "double fn (x: Int): Int { mul(x, 2) }\n\nfn (y: Int): Int { mul(y, 3) }"
        ));
        assert!(warned("f fn (x) { x }, (y: Any) { y }"));
        assert!(warned("f fn (): Int { 1 }\nfn (): Int { 2 }"));
        assert!(warned(
            "T type { x: Int }\nfn (s: Str): T { T({x: 1}) }\nfn (t: Str): T { T({x: 2}) }"
        ));
        // The last one is called for every argument, `lazy` or not.
        assert!(warned(
            "f fn (x: Int): Int { 1 }\nfn (lazy x: Int): Int { 2 }"
        ));

        // Each repeat is reported where it is, under the name in the source.
        let reported = |source: &str| {
            let warnings = compile_and_get_warnings(&format!("::twice ns\n\n{source}\n"));
            let repeats = warnings.into_iter().filter_map(|warning| match warning {
                CompilerError::Constraint {
                    code: "duplicate-overload",
                    message,
                    location: Some(location),
                    ..
                } => Some((message, location.line)),
                _ => None,
            });
            repeats.collect::<Vec<_>>()
        };
        let already = |name: &str, types: &str| {
            format!(
                "`{name}` already has an overload that takes ({types}), and only the last one is called"
            )
        };
        assert_eq!(
            reported("f\nfn (x: Int): Int { 1 }\nfn (y: Int): Int { 2 }\nfn (z: Int): Int { 3 }"),
            [(already("f", "Int"), 5), (already("f", "Int"), 6)]
        );
        assert_eq!(
            reported("f fn\n(): Int { 1 },\n(): Int { 2 }"),
            [(already("f", ""), 5)]
        );
        assert_eq!(
            reported(
                "P type { x: Int }\nP -> Str\nfn (p: P): Str { \"a\" }\nfn (p: P): Str { \"b\" }"
            ),
            [(already("P -> Str", "P"), 6)]
        );

        for apart in [
            "f fn (x: Int): Int { x }\nfn (x: Str): Str { x }\nfn (x: Int, y: Int): Int { y }",
            "f fn (x: Int): Int { x }\nfn (...x: Int): Vec { x }",
            "f fn (x: Int): Int { x }\ng fn (x: Int): Int { x }",
        ] {
            assert!(!warned(apart), "{apart}");
        }
    }

    /// Every `where` form compiles cleanly when its predicates are pure,
    /// return a Bool, and no literal fails them.
    #[test]
    fn test_where_constraints_compile() {
        let source = r#"
            ::test ns

            Port type Int where between(%, 1, 65535)
            Cents type Int where gte(%, 0)
            Window type { start: Int, finish: Int } where lte(%.start, %.finish)
            Order type {
                items: Vec<Str> where between(length(%), 1, 100),
                total: Cents,
            }
            listen fn (port: Port): Str { "ok" }
            retry-delay fn (attempt: Int where between(%, 1, 10)): Int where lte(%, 30000) {
                mul(attempt, 1000)
            }
            withdraw fn (amount: Int, balance: Int)
                where and(gt(%.amount, 0), lte(%.amount, %.balance))
                : Int where gte(%, 0)
            {
                sub(balance, amount)
            }
            max-retries: Int 3 where between(%, 0, 10)
            a listen(8080)
            b Port(443)
        "#;
        let errors = compile_and_get_type_errors(source);
        assert!(errors.is_empty(), "Expected no errors. Got: {:?}", errors);
    }

    /// A `where` predicate is an ordinary function argument under the `%`
    /// rule, so a nested implicit lambda is rejected.
    #[test]
    fn test_where_predicate_rejects_nested_placeholder() {
        let source = r#"
            ::test ns
            Positives type Vec<Int> where all(%, gt(%, 0))
        "#;
        let errors = compile_and_get_type_errors(source);
        assert!(
            has_error_type(&errors, |e| matches!(
                e,
                CompilerError::NestedPlaceholder { function, .. } if function == "::hot::type/predicate"
            )),
            "Expected nested-placeholder. Got: {:?}",
            errors
        );
        assert!(
            errors
                .iter()
                .any(|e| e.to_string().contains("a `where` predicate")),
            "The message should name the `where` predicate. Got: {:?}",
            errors
        );

        let source = r#"
            ::test ns
            Positives type Vec<Int> where all(%, (n) { gt(n, 0) })
            Small type Vec<Int> where all(%, %(lt(%, 10)))
        "#;
        let errors = compile_and_get_type_errors(source);
        assert!(
            errors.is_empty(),
            "Explicit inner lambdas compile. Got: {:?}",
            errors
        );
    }

    /// A predicate that reaches an impure native, even through helpers, is
    /// rejected, with the call chain in the message.
    #[test]
    fn test_where_predicate_must_be_pure() {
        let source = r#"
            ::test ns
            sku-exists fn (sku: Str): Bool { is-ok(::hot::http/get(sku)) }
            KnownSku type Str where sku-exists(%)
        "#;
        let errors = compile_and_get_type_errors(source);
        assert!(
            has_constraint_code(&errors, "impure-constraint"),
            "Expected impure-constraint. Got: {:?}",
            errors
        );
        let message = errors
            .iter()
            .find(|e| constraint_code(e) == Some("impure-constraint"))
            .map(|e| e.to_string())
            .unwrap_or_default();
        assert!(
            message.contains("::hot::http") && message.contains("::test/sku-exists"),
            "The message should name the native and the path to it: {}",
            message
        );
    }

    /// A predicate whose result is definitely not a Bool is rejected.
    #[test]
    fn test_where_predicate_must_return_bool() {
        let source = r#"
            ::test ns
            Named type Str where length(%)
        "#;
        let errors = compile_and_get_type_errors(source);
        assert!(
            has_constraint_code(&errors, "constraint-not-bool"),
            "Expected constraint-not-bool. Got: {:?}",
            errors
        );

        // `and`, `or` and `if` of Bools are Bools.
        let source = r#"
            ::test ns
            Ranged type Int where and(gte(%, 0), or(lt(%, 10), eq(%, 99)))
            Picked type Int where if(gt(%, 0), lt(%, 10), eq(%, -1))
        "#;
        let errors = compile_and_get_type_errors(source);
        assert!(
            errors.is_empty(),
            "Bool predicates compile. Got: {:?}",
            errors
        );
    }

    /// A refined lazy parameter, and a precondition on a signature with a
    /// lazy parameter, are unsupported.
    #[test]
    fn test_where_rejects_lazy_parameters() {
        for source in [
            r#"
            ::test ns
            f fn (lazy x: Int where gt(%, 0)): Int { do x }
            "#,
            r#"
            ::test ns
            g fn (lazy x: Int, y: Int) where gt(%.y, 0): Int { y }
            "#,
        ] {
            let errors = compile_and_get_type_errors(source);
            assert!(
                has_constraint_code(&errors, "unsupported-constraint"),
                "Expected unsupported-constraint for {}. Got: {:?}",
                source,
                errors
            );
        }
    }

    /// A type declared in a function body is checked as one at the top of
    /// the namespace is: a literal that fails its constraint is a compile
    /// error, whether the constraint is a literal union, an inline `where`
    /// on a field or a payload, or a `where` of its own.
    #[test]
    fn test_where_checks_constrained_local_types() {
        for (types, failing, passing) in [
            ("F type \"a\" | \"b\"", "F(\"c\")", "F(\"a\")"),
            (
                "R type { n: Int where gt(%, 0) }",
                "R({n: -1})",
                "R({n: 1})",
            ),
            ("E enum { V(Int where gt(%, 0)) }", "E.V(-1)", "E.V(1)"),
            ("P type Int where gt(%, 0)", "P(-1)", "P(1)"),
        ] {
            for (call, fails) in [(failing, true), (passing, false)] {
                let local = format!("::test ns\nf fn (): Any {{\n  {types}\n  {call}\n}}\n");
                let top = format!("::test ns\n{types}\nf fn (): Any {{\n  {call}\n}}\n");
                for source in [local, top] {
                    let errors = compile_and_get_type_errors(&source);
                    assert_eq!(
                        has_constraint_code(&errors, "constraint-violation"),
                        fails,
                        "{source}\nGot: {errors:?}"
                    );
                    assert!(
                        !has_constraint_code(&errors, "unsupported-constraint"),
                        "{source}\nGot: {errors:?}"
                    );
                }
            }
        }
    }

    /// Bounded constant evaluation rejects literals that fail a constraint:
    /// constructor arguments, typed bindings and call arguments.
    #[test]
    fn test_where_rejects_failing_literals() {
        let source = r#"
            ::test ns
            Port type Int where between(%, 1, 65535)
            AboveTwo type Int where gt(%, 2)
            listen fn (port: Port): Str { "ok" }
            a Port(70000)
            three: AboveTwo 1
            b listen(0)
        "#;
        let errors = compile_and_get_type_errors(source);
        let violations: Vec<String> = errors
            .iter()
            .filter(|e| constraint_code(e) == Some("constraint-violation"))
            .map(|e| e.to_string())
            .collect();
        assert_eq!(
            violations.len(),
            3,
            "Expected three constraint-violation errors. Got: {:?}",
            errors
        );
        assert!(violations.iter().any(|m| m.contains("70000 fails `Port`")));
        assert!(violations.iter().any(|m| m.contains("1 fails `AboveTwo`")));
        assert!(violations.iter().any(|m| m.contains("0 fails `Port`")));
    }

    /// A literal enum payload is checked against the payload's type, named
    /// or an inline `where`, as a record's literal fields are.
    #[test]
    fn test_where_rejects_failing_variant_payloads() {
        let source = r#"
            ::test ns
            Positive type Int where gt(%, 0)
            Fruit type "apple" | "banana"
            Due enum { Hours(Positive), Days(Int where gt(%, 0)), Pick(Fruit) }
            a Due.Hours(0)
            b Due.Days(-1)
            c Due.Pick("pear")
            d Due.Hours(2)
            e Due.Days(3)
            f Due.Pick("apple")
        "#;
        let found = violations(source);
        assert_eq!(found.len(), 3, "Got: {:?}", found);
        assert!(found.iter().any(|m| m.contains("0 fails `Positive`")));
        assert!(found.iter().any(|m| m.contains("-1 fails `gt(%, 0)`")));
        assert!(
            found
                .iter()
                .any(|m| m.contains("\"pear\" isn't one of the values of `Fruit`"))
        );
    }

    /// A record's `where` clauses and closed literal-union fields still
    /// apply when its constructor is declared separately, as `A type fn
    /// (…)`, before or after the fields.
    #[test]
    fn test_where_kept_with_separate_type_fn() {
        let source = r#"
            ::test ns
            Fruit type "apple" | "banana"
            A type { x: Int, y: Int } where lte(%.x, 100)
            A type fn (x: Int, y: Int): A { A({x, y}) }
            B type fn (x: Int, y: Int): B { B({x, y}) }
            B type { x: Int where lte(%, 100), y: Int }
            Basket type { fruit: Fruit, n: Int }
            Basket type fn (f: Str, n: Int): Basket { Basket({fruit: f, n}) }
            a A({x: 200, y: 1})
            b B({x: 300, y: 1})
            c Basket({fruit: "kiwi", n: 1})
            ok-a A({x: 1, y: 1})
            ok-b B({x: 2, y: 1})
            ok-c Basket({fruit: "apple", n: 1})
        "#;
        let found = violations(source);
        assert_eq!(found.len(), 3, "Got: {:?}", found);
        assert!(
            found
                .iter()
                .any(|m| m.contains("fails `A` (lte(%.x, 100))"))
        );
        assert!(found.iter().any(|m| m.contains("300 fails `lte(%, 100)`")));
        assert!(
            found
                .iter()
                .any(|m| m.contains("\"kiwi\" isn't one of the values of `Fruit`"))
        );
    }

    /// An exact Dec meets an `Int` refinement as the Int it converts to at
    /// run time, so `200.0` passes `in(%, [200, 204])`.
    #[test]
    fn test_where_converts_exact_numbers_before_the_predicate() {
        let source = r#"
            ::test ns
            Code type Int where in(%, [200, 204])
            Server type { code: Code }
            Rate type Dec where eq(%, 2.0)
            a Server({code: 200.0})
            b: Code 204.0
            c: Rate 2
            d Server({code: 404.0})
            e: Code 201.0
        "#;
        let found = violations(source);
        assert_eq!(found.len(), 2, "Got: {:?}", found);
        assert!(found.iter().any(|m| m.contains("404.0 fails `Code`")));
        assert!(found.iter().any(|m| m.contains("201.0 fails `Code`")));
    }

    fn violations(source: &str) -> Vec<String> {
        compile_and_get_type_errors(source)
            .iter()
            .filter(|e| constraint_code(e) == Some("constraint-violation"))
            .map(|e| e.to_string())
            .collect()
    }

    /// A box configuration's literal `registry-auth` must be `{secret: Str}`:
    /// it names a context secret, so a registry token never sits in source.
    /// The messages never repeat the literal, which may be the token.
    #[test]
    fn test_registry_auth_takes_only_a_secret_name() {
        let source = r#"
            ::test ns
            ::box ::hot::box
            good-ctor ::box/BoxConf({image: "ghcr.io/a/b:1", registry-auth: ::box/BoxRegistryAuth({secret: "ghcr-pull"})})
            good-map ::box/BoxConf({image: "ghcr.io/a/b:1", registry-auth: {secret: "ghcr-pull"}})
            none ::box/BoxConf({image: "alpine", registry-auth: null})
            name "ghcr-pull"
            computed ::box/BoxConf({image: "ghcr.io/a/b:1", registry-auth: {secret: name}})
            bare ::box/BoxConf({image: "ghcr.io/a/b:1", registry-auth: "ghp_bareTokenLiteral"})
            token ::box/BoxConf({image: "ghcr.io/a/b:1", registry-auth: {secret: "x", token: "ghp_mapTokenLiteral"}})
            number ::box/BoxRegistryAuth({secret: 3})
            empty ::box/BoxRegistryAuth({secret: ""})
            missing ::box/BoxRegistryAuth({})
            named ::box/BoxRegistryAuth(secret: 3)
            started fn () { ::box/start({image: "ghcr.io/a/b:1", registry-auth: {password: "ghp_startTokenLiteral"}}) }
        "#;
        let errors: Vec<String> = compile_and_get_type_errors(source)
            .iter()
            .filter(|e| constraint_code(e) == Some("invalid-registry-auth"))
            .map(|e| e.to_string())
            .collect();
        assert_eq!(errors.len(), 7, "Got: {:?}", errors);
        for expected in [
            "`registry-auth` must be a map like {secret: \"ghcr-pull\"}",
            "`registry-auth` takes only `secret`, the name of a context secret, not `token`",
            "`registry-auth` takes only `secret`, the name of a context secret, not `password`",
            "`registry-auth.secret` must be a Str naming a context secret",
            "`registry-auth.secret` must name a context secret",
            "`registry-auth` needs `secret`",
        ] {
            assert!(
                errors.iter().any(|m| m.contains(expected)),
                "Expected {expected:?} in {errors:?}"
            );
        }
        assert!(
            errors.iter().all(|m| !m.contains("TokenLiteral")),
            "A diagnostic repeated a token: {errors:?}"
        );
    }

    /// `registry-auth` is checked through var imports of `BoxConf`,
    /// `BoxRegistryAuth` and `start` too.
    #[test]
    fn test_registry_auth_checked_through_var_imports() {
        let source = r#"
            ::test ns
            BoxConf ::hot::box/BoxConf
            BoxRegistryAuth ::hot::box/BoxRegistryAuth
            start ::hot::box/start
            conf BoxConf({image: "ghcr.io/a/b:1", registry-auth: {secret: "x", token: "ghp_confTokenLiteral"}})
            auth BoxRegistryAuth({token: "ghp_authTokenLiteral"})
            started fn () { start({image: "ghcr.io/a/b:1", registry-auth: {password: "ghp_startTokenLiteral"}}) }
            good BoxConf({image: "ghcr.io/a/b:1", registry-auth: BoxRegistryAuth({secret: "ghcr-pull"})})
        "#;
        let errors: Vec<String> = compile_and_get_type_errors(source)
            .iter()
            .filter(|e| constraint_code(e) == Some("invalid-registry-auth"))
            .map(|e| e.to_string())
            .collect();
        assert_eq!(errors.len(), 3, "Got: {:?}", errors);
        assert!(
            errors.iter().all(|m| !m.contains("TokenLiteral")),
            "A diagnostic repeated a token: {errors:?}"
        );
    }

    /// A predicate that calls a pure function of the program is evaluated
    /// through it: a single-expression body, local bindings and `cond`.
    #[test]
    fn test_where_rejects_failing_literals_through_user_functions() {
        let source = r#"
            ::test ns
            short fn (s: Str): Bool { lte(length(s), 3) }
            max-len 3
            fits fn (s: Str): Bool {
                n length(s)
                lte(n, max-len)
            }
            sized fn cond (n: Int): Bool {
                lt(n, 0) => { false }
                => { short-int(n) }
            }
            short-int fn (n: Int): Bool { lt(n, 100) }
            Tiny type Str where short(%)
            Fitted type Str where fits(%)
            Sized type Int where sized(%)
            take fn (s: Str where short(%)): Str { s }
            t: Tiny "too long"
            f: Fitted "also too long"
            s: Sized 100
            a take("long again")
        "#;
        let found = violations(source);
        assert_eq!(found.len(), 4, "Expected four violations. Got: {:?}", found);
        assert!(
            found
                .iter()
                .any(|m| m.contains("\"too long\" fails `Tiny`"))
        );
        assert!(
            found
                .iter()
                .any(|m| m.contains("\"also too long\" fails `Fitted`"))
        );
        assert!(found.iter().any(|m| m.contains("100 fails `Sized`")));
        assert!(
            found
                .iter()
                .any(|m| m.contains("\"long again\" fails `short(%)`"))
        );

        let passing = r#"
            ::test ns
            short fn (s: Str): Bool { lte(length(s), 3) }
            sized fn cond (n: Int): Bool {
                lt(n, 0) => { false }
                => { true }
            }
            Tiny type Str where short(%)
            Sized type Int where sized(%)
            t: Tiny "abc"
            s: Sized 7
        "#;
        let errors = compile_and_get_type_errors(passing);
        assert!(
            errors.is_empty(),
            "Passing literals compile. Got: {:?}",
            errors
        );
    }

    /// Evaluation gives up, reporting nothing, on what it can't follow:
    /// recursion past its budget, a refined parameter, a parameter type the
    /// literal doesn't have, and a function it doesn't know.
    #[test]
    fn test_where_user_function_evaluation_gives_up_quietly() {
        let source = r#"
            ::test ns
            countdown fn cond (n: Int): Bool {
                lte(n, 0) => { false }
                => { countdown(sub(n, 1)) }
            }
            guarded fn (n: Int where gt(%, 0)): Bool { false }
            typed fn (n: Int): Bool { false }
            opaque fn (s: Str): Bool { eq(uppercase(s), "X") }
            Deep type Int where countdown(%)
            Guarded type Int where guarded(%)
            Typed type Str where typed(%)
            Opaque type Str where opaque(%)
            d: Deep 1000
            g: Guarded 0
            t: Typed "x"
            o: Opaque "y"
        "#;
        let found = violations(source);
        assert!(found.is_empty(), "Expected no violations. Got: {:?}", found);
    }

    /// Literal fields of a constructor call, named or in Map form, are
    /// checked against their field types, with the field's path.
    #[test]
    fn test_where_rejects_failing_constructor_fields() {
        let source = r#"
            ::test ns
            Pos type Int where gt(%, 0)
            Fruit type "apple" | "banana"
            Rec type { n: Int where gt(%, 0) }
            Typed type { p: Pos, f: Fruit, q: Pos? }
            Outer type { inner: Rec }
            Circle type { radius: Dec where gt(%, 0) }
            Shape enum { Circle(Circle), Point }
            a Rec(n: 0)
            b Rec({n: -1})
            c Typed(p: 0, f: "kiwi", q: 0)
            d Outer({inner: {n: 0}})
            e Shape.Circle(radius: 0.0)
        "#;
        let found = violations(source);
        assert_eq!(
            found.len(),
            7,
            "Expected seven violations. Got: {:?}",
            found
        );
        assert!(
            found
                .iter()
                .any(|m| m.contains("0 fails `gt(%, 0)` at `n` of `Rec`"))
        );
        assert!(
            found
                .iter()
                .any(|m| m.contains("-1 fails `gt(%, 0)` at `n` of `Rec`"))
        );
        assert!(
            found
                .iter()
                .any(|m| m.contains("0 fails `Pos` (gt(%, 0)) at `p` of `Typed`"))
        );
        assert!(
            found
                .iter()
                .any(|m| m.contains("0 fails `Pos` (gt(%, 0)) at `q` of `Typed`"))
        );
        assert!(found.iter().any(
            |m| m.contains("\"kiwi\" isn't one of the values of `Fruit`")
                && m.contains("at `f` of `Typed`")
        ));
        assert!(found.iter().any(|m| m.contains("at `inner.n` of `Outer`")));
        assert!(
            found
                .iter()
                .any(|m| m.contains("0.0 fails `gt(%, 0)` at `radius` of `Circle`"))
        );

        let passing = r#"
            ::test ns
            Pos type Int where gt(%, 0)
            Rec type { n: Int where gt(%, 0) }
            Typed type { p: Pos, q: Pos? }
            x 0
            a Rec(n: 1)
            b Rec({n: x})
            c Typed(p: 3, q: null)
        "#;
        let errors = compile_and_get_type_errors(passing);
        assert!(
            errors.is_empty(),
            "Passing fields compile. Got: {:?}",
            errors
        );
    }

    /// A record's invariant is checked when every field it reads is a literal.
    #[test]
    fn test_where_rejects_failing_record_invariants() {
        let source = r#"
            ::test ns
            Range type { low: Int, high: Int } where lte(%.low, %.high)
            a Range(low: 5, high: 1)
            b Range({low: 3, high: 2})
        "#;
        let found = violations(source);
        assert_eq!(found.len(), 2, "Expected two violations. Got: {:?}", found);
        assert!(
            found
                .iter()
                .all(|m| m.contains("fails `Range` (lte(%.low, %.high))"))
        );

        let passing = r#"
            ::test ns
            Range type { low: Int, high: Int } where lte(%.low, %.high)
            x 0
            a Range(low: 1, high: 5)
            b Range(low: 5, high: x)
        "#;
        let errors = compile_and_get_type_errors(passing);
        assert!(
            errors.is_empty(),
            "Passing records compile. Got: {:?}",
            errors
        );
    }

    /// Typed bindings inside function bodies are checked like top-level ones.
    #[test]
    fn test_where_rejects_failing_literals_in_bodies() {
        let source = r#"
            ::test ns
            Pos type Int where gt(%, 0)
            Fruit type "apple" | "banana"
            main fn (): Int {
                x: Pos 0
                f: Fruit "kiwi"
                limit: Int 0 where gt(%, 0)
                inner (y) {
                    z: Pos -2
                    z
                }
                x
            }
        "#;
        let found = violations(source);
        assert_eq!(found.len(), 4, "Expected four violations. Got: {:?}", found);
        assert!(found.iter().any(|m| m.contains("0 fails `Pos`")));
        assert!(found.iter().any(|m| m.contains("-2 fails `Pos`")));
        assert!(
            found
                .iter()
                .any(|m| m.contains("\"kiwi\" isn't one of the values of `Fruit`"))
        );
        assert!(found.iter().any(|m| m.contains("0 fails `gt(%, 0)`")));

        let passing = r#"
            ::test ns
            Pos type Int where gt(%, 0)
            main fn (): Int {
                x: Pos 1
                x
            }
        "#;
        let errors = compile_and_get_type_errors(passing);
        assert!(
            errors.is_empty(),
            "Passing bindings compile. Got: {:?}",
            errors
        );
    }

    /// A literal outside an open union's known values is a warning, and a
    /// refined primitive used with `is-type` warns that it is untagged.
    #[test]
    fn test_where_warnings() {
        let source = r#"
            ::test ns
            TrackLinks type open "None" | "HtmlAndText"
            describe fn (mode: TrackLinks): Str { mode }
            a describe("HtmlOnly")
            Port type Int where between(%, 1, 65535)
            b is-type(443, Port)
        "#;
        let warnings = compile_and_get_warnings(source);
        assert!(
            has_constraint_code(&warnings, "unknown-literal"),
            "Expected unknown-literal. Got: {:?}",
            warnings
        );
        assert!(
            has_constraint_code(&warnings, "where-changes-representation"),
            "Expected where-changes-representation. Got: {:?}",
            warnings
        );
        let errors = compile_and_get_type_errors(source);
        assert!(
            errors.is_empty(),
            "Warnings don't fail compilation. Got: {:?}",
            errors
        );
    }

    /// A var import of another namespace's type (`Port ::a/Port`) resolves
    /// as the full path does, through a namespace alias and an import of an
    /// import too: a refinement accepts its base type and refuses a literal
    /// its constraint rejects.
    #[test]
    fn test_imported_refinement_types_resolve_as_their_full_path() {
        let declarations = r#"
            ::a ns
            Port type Int where gt(%, 0)
            Name type Str where gt(length(%), 0)

            ::c ns
            ::x ::a
            Port ::a/Port
            Name ::x/Name
            g fn (p: Port): Int { p }
            gn fn (n: Name): Str { n }
            g-full fn (p: ::a/Port): Int { p }

            ::d ns
            P ::c/Port
            h fn (p: P): Int { p }
        "#;

        let passing = format!(
            r#"{declarations}
            ::calls ns
            port ::c/g(5)
            name ::c/gn("x")
            chained ::d/h(5)
            in-body fn (): Int {{ ::c/g(5) }}
            "#
        );
        let errors = compile_and_get_type_errors(&passing);
        assert!(errors.is_empty(), "Expected no errors. Got: {:?}", errors);

        let failing = format!(
            r#"{declarations}
            ::calls ns
            Port ::a/Port
            port ::c/g(0)
            full ::c/g-full(0)
            name ::c/gn("")
            chained ::d/h(0)
            binding: Port 0
            "#
        );
        let found = violations(&failing);
        assert_eq!(
            found.len(),
            5,
            "Each failing literal is a constraint-violation. Got: {:?}",
            found
        );
        assert_eq!(
            found
                .iter()
                .filter(|m| m.contains("0 fails `Port`"))
                .count(),
            3
        );
        assert!(found.iter().any(|m| m.contains("0 fails `P` (gt(%, 0))")));
        assert!(found.iter().any(|m| m.contains("\"\" fails `Name`")));
    }

    /// An imported type keeps its own fields when another namespace declares
    /// a type with the same short name.
    #[test]
    fn test_imported_type_is_not_a_same_named_type() {
        let source = r#"
            ::a ns
            Identity type { id: Str }

            ::b ns
            Identity type { name: Str }

            ::c ns
            Identity ::a/Identity
            id-of fn (x: Identity): Str { x.id }
        "#;
        let warnings = compile_and_get_warnings(source);
        assert!(
            !warnings
                .iter()
                .any(|w| matches!(w, CompilerError::UnknownField { .. })),
            "`id` is a field of `::a/Identity`. Got: {:?}",
            warnings
        );
    }

    /// An import of core `Result` is no local `Result`: a match naming
    /// `Result.Ok` still takes every Ok, whatever another namespace's own
    /// `Result` declares.
    #[test]
    fn test_imported_result_still_names_core_result() {
        let source = r#"
            ::other ns
            Result enum { OkVal, ErrVal }

            ::c ns
            Result ::hot::type/Result
            pick fn (): Int {
                r Result.Ok(1)
                match r {
                    Result.Ok => { r }
                    Result.Err => { 0 }
                }
            }
        "#;
        let errors = compile_and_get_type_errors(source);
        assert!(errors.is_empty(), "Expected no errors. Got: {:?}", errors);
    }

    /// A parameter's predicate can't use another parameter; the error points
    /// to argument-list preconditions.
    #[test]
    fn test_where_parameter_predicate_cannot_use_other_parameters() {
        let source = r#"
            ::test ns
            clamp fn (low: Int, high: Int where gte(%, low)): Int { high }
        "#;
        let errors = compile_and_get_type_errors(source);
        assert!(
            errors
                .iter()
                .any(|e| constraint_code(e) == Some("invalid-constraint")
                    && e.to_string().contains("uses `low`, another parameter")),
            "Expected invalid-constraint. Got: {:?}",
            errors
        );
    }

    /// An open literal union doesn't open a closed enum that has the same
    /// short name in another namespace, so matching the enum still needs no
    /// default arm.
    #[test]
    fn test_open_union_does_not_open_a_same_named_enum() {
        let source = r#"
            ::a ns
            Role type open "user" | "assistant"

            ::b ns
            Role enum { User, Assistant }
            describe fn (r: Role): Str {
                match r {
                    Role.User => { "user" }
                    Role.Assistant => { "assistant" }
                }
            }
        "#;
        let errors = compile_and_get_type_errors(source);
        assert!(errors.is_empty(), "Expected no errors. Got: {:?}", errors);
    }

    /// A `match` is checked against its subject's own enum, not another
    /// namespace's enum of the same name: one module's open `Shape` doesn't
    /// open another's closed `Shape`, or lend it its variants.
    #[test]
    fn test_match_checks_the_subjects_own_enum() {
        let source = r#"
            ::shapes::a ns
            Shape enum open { Dot, Line }

            ::shapes::b ns
            Shape enum { Dot, Line, Arc }

            ::shapes::c ns
            open-with-default fn (s: ::shapes::a/Shape): Str {
                match s {
                    Shape.Dot => { "dot" }
                    _ => { "other" }
                }
            }
            open-missing-default fn (s: ::shapes::a/Shape): Str {
                match s {
                    Shape.Dot => { "dot" }
                    Shape.Line => { "line" }
                }
            }
            closed-covered fn (s: ::shapes::b/Shape): Str {
                match s {
                    Shape.Dot => { "dot" }
                    Shape.Line => { "line" }
                    Shape.Arc => { "arc" }
                }
            }
            closed-missing fn (s: ::shapes::b/Shape): Str {
                match s {
                    Shape.Dot => { "dot" }
                    Shape.Line => { "line" }
                }
            }
        "#;
        let errors = compile_and_get_type_errors(source);
        let open_errors = errors
            .iter()
            .filter(|e| matches!(e, CompilerError::OpenEnumMatchMissingDefault { .. }))
            .count();
        assert_eq!(
            open_errors, 1,
            "Only the open enum's match needs a default arm. Got: {:?}",
            errors
        );
        let missing: Vec<&Vec<String>> = errors
            .iter()
            .filter_map(|e| match e {
                CompilerError::NonExhaustiveMatch {
                    missing_variants, ..
                } => Some(missing_variants),
                _ => None,
            })
            .collect();
        assert_eq!(
            missing,
            vec![&vec!["Arc".to_string()]],
            "The closed enum's match misses `Arc`. Got: {:?}",
            errors
        );
    }

    /// `and`, `or`, `if` and `not` infer the union of their result types, so
    /// a definite mismatch with a binding's annotation is reported.
    #[test]
    fn test_logic_functions_infer_precise_types() {
        let source = r#"
            ::test ns
            a: Int and(true, false)
            b: Str not(true)
            c: Int if(true, "yes", "no")
            d: Bool or(true, false)
        "#;
        let warnings = compile_and_get_warnings(source);
        let mismatched: Vec<String> = warnings
            .iter()
            .filter_map(|w| match w {
                CompilerError::AnnotationMismatch { name, .. } => Some(name.clone()),
                _ => None,
            })
            .collect();
        for name in ["a", "b", "c"] {
            assert!(
                mismatched.iter().any(|m| m == name),
                "Expected an annotation mismatch for `{}`. Got: {:?}",
                name,
                warnings
            );
        }
        assert!(
            !mismatched.iter().any(|m| m == "d"),
            "`or` of Bools is a Bool. Got: {:?}",
            warnings
        );
    }

    fn warnings_with_code(source: &str, code: &str) -> Vec<String> {
        compile_and_get_warnings(source)
            .iter()
            .filter(|w| constraint_code(w) == Some(code))
            .map(|w| w.to_string())
            .collect()
    }

    /// `is-null` or `is-some` on a parameter declared without `?` warns. A
    /// nullable, `Any`, `Result` or untyped parameter doesn't, nor does a name
    /// rebound in the body or a field of the parameter.
    #[test]
    fn test_null_check_on_a_non_nullable_parameter_warns() {
        let source = r#"
            ::test ns
            User type { name: Str? }
            Mode type "a" | "b"
            MaybeMode type "a" | null

            str-param fn (x: Str): Bool { is-null(x) }
            some-check fn (x: Int): Bool { is-some(x) }
            nested fn (x: Map): Bool { not(is-null(x)) }
            struct-param fn (x: User): Bool { is-null(x) }
            literal-union fn (x: Mode): Bool { is-null(x) }
            union-param fn (x: Str | Bytes): Bool { is-null(x) }
            in-lambda fn (x: Vec): Bool { (y: Str) { is-null(y) }("a") }
            outer-param fn (x: Str): Fn { () { is-null(x) } }
            flow-fn fn cond (x: Str): Bool {
                is-null(x) => { true }
                => { false }
            }

            nullable fn (x: Str?): Bool { is-null(x) }
            union-null fn (x: Str | Null): Bool { is-null(x) }
            nullable-literal fn (x: MaybeMode): Bool { is-null(x) }
            any-param fn (x: Any): Bool { is-null(x) }
            untyped fn (x): Bool { is-null(x) }
            result-param fn (x: Result): Bool { is-null(x) }
            lazy-param fn (lazy x: Str): Bool { is-null(x) }
            rebound fn (x: Str): Bool {
                x get({}, "k")
                is-null(x)
            }
            field fn (x: User): Bool { is-null(x.name) }
        "#;
        let warnings = warnings_with_code(source, "null-check-on-non-nullable");
        assert_eq!(warnings.len(), 9, "{warnings:#?}");
    }

    /// A literal `null` for a parameter declared without `?` warns, unless a
    /// same-arity overload takes it, and `Any`, `Result` and nullable
    /// parameters take it.
    #[test]
    fn test_null_argument_for_a_non_nullable_parameter_warns() {
        let source = r#"
            ::test ns
            one fn (x: Str): Any { x }
            two fn (x: Str, y: Int): Any { x }
            nullable fn (x: Str?): Any { x }
            anything fn (x: Any): Any { x }
            result-param fn (x: Result): Any { x }
            overloaded
            fn (x: Str): Any { x },
               (x: Null): Any { x }
            many fn (...xs: Str): Any { xs }

            warns-one fn (): Any { one(null) }
            warns-two fn (): Any { two("a", null) }
            warns-pipe fn (): Any { "a" |> two(null) }
            warns-many fn (): Any { many("a", null) }

            quiet fn (): Vec {
                [nullable(null), anything(null), result-param(null), overloaded(null), one("a")]
            }
        "#;
        let warnings = warnings_with_code(source, "null-for-non-nullable");
        assert_eq!(warnings.len(), 4, "{warnings:#?}");
    }

    fn impossible_comparisons(source: &str) -> Vec<String> {
        compile_and_get_warnings(source)
            .iter()
            .filter(|w| constraint_code(w) == Some("impossible-comparison"))
            .map(|w| w.to_string())
            .collect()
    }

    /// `eq` or `ne` between a value of a closed literal union and a literal
    /// outside it warns: `eq` is always false, `ne` always true. A member,
    /// `null`, an open union and a plain `Str` don't.
    #[test]
    fn test_comparison_with_a_literal_outside_a_closed_union_warns() {
        let source = r#"
            ::test ns
            CausedBy type "company" | "broker"
            Channel type open "email" | "phone"
            Order type { caused-by: CausedBy }

            param fn (c: CausedBy): Bool { eq(c, "compnay") }
            negated fn (c: CausedBy): Bool { ne(c, "compnay") }
            reversed fn (c: CausedBy): Bool { eq("compnay", c) }
            nullable fn (c: CausedBy?): Bool { eq(c, "compnay") }
            binding fn (): Bool {
                c: CausedBy "company"
                eq(c, "brokr")
            }
            field fn (o: Order): Bool { eq(o.caused-by, "compnay") }
            inline fn (c: "a" | "b"): Bool { eq(c, "c") }
            nested fn (c: CausedBy): Int { if(eq(c, 5), 1, 2) }

            member fn (c: CausedBy): Bool { eq(c, "company") }
            null-check fn (c: CausedBy?): Bool { eq(c, null) }
            open fn (c: Channel): Bool { eq(c, "fax") }
            plain fn (s: Str): Bool { eq(s, "compnay") }
        "#;
        let errors = compile_and_get_type_errors(source);
        assert!(errors.is_empty(), "Expected no errors. Got: {:?}", errors);

        let found = impossible_comparisons(source);
        assert_eq!(
            found.len(),
            8,
            "One warning per comparison. Got: {:?}",
            found
        );
        assert!(found.iter().any(|m| m.contains(
            r#""compnay" isn't one of the values of `CausedBy` ("company" | "broker"), so this `eq` is always false"#
        )));
        assert!(
            found
                .iter()
                .any(|m| m.contains("so this `ne` is always true"))
        );
        assert!(found.iter().any(|m| m.contains("of `CausedBy?`")));
        assert!(found.iter().any(|m| m.contains(
            r#""c" isn't one of the values of `"a" | "b"`, so this `eq` is always false"#
        )));
        assert!(found.iter().any(|m| m.contains("5 isn't one of")));
    }

    /// The union may come from another namespace. A local `eq` that
    /// shadows the core one isn't checked.
    #[test]
    fn test_comparison_check_across_namespaces_and_shadowing() {
        let source = r#"
            ::d ns
            CausedBy type "company" | "broker"

            ::e ns
            other fn (c: ::d/CausedBy): Bool { eq(c, "compnay") }

            ::f ns
            eq fn (a: Any, b: Any): Bool { true }
            shadowed fn (c: ::d/CausedBy): Bool { eq(c, "compnay") }
        "#;
        let found = impossible_comparisons(source);
        assert_eq!(found.len(), 1, "Only `::e/other` warns. Got: {:?}", found);
    }

    /// The names of the unresolved-name errors and warnings in `found`.
    fn unresolved_names(found: &[CompilerError]) -> Vec<String> {
        found
            .iter()
            .filter_map(|e| match e {
                CompilerError::UnresolvedVariable { var_name, .. } => Some(var_name.clone()),
                CompilerError::UnresolvedFunction { func_name, .. } => Some(func_name.clone()),
                CompilerError::Constraint {
                    code: "unresolved-variable" | "unresolved-function",
                    message,
                    ..
                } => message.split('\'').nth(1).map(str::to_string),
                _ => None,
            })
            .collect()
    }

    /// A capitalized constructor call resolves like any other name, as the
    /// VM resolves it: a type in the current namespace, an alias or a
    /// `core: true` type (`Event`, `Str`). `::hot::event/EventDetail` is
    /// none of those outside its namespace, so `EventDetail(...)` there is
    /// an error, as it fails at run time; the qualified call is fine. A
    /// `Source -> Target` arrow doesn't make `Target` resolvable elsewhere:
    /// the VM keys arrows by qualified names only.
    #[test]
    fn test_unqualified_ctor_of_other_namespace_type_is_unresolved() {
        let source = r#"
            ::acme::support ns
            Ticket type { id: Str }
            Detail ::hot::event/EventDetail
            Code type { code: Int }
            Int -> Code fn (n: Int): Code { {code: n} }

            bare fn (): Any { EventDetail({id: Uuid(), type: "x", time: ::hot::time/now()}) }
            unknown fn (): Any { NoSuchType({a: 1}) }
            qualified fn (): Any { ::hot::event/EventDetail({id: Uuid(), type: "x", time: ::hot::time/now()}) }
            aliased fn (): Any { Detail({id: Uuid(), type: "x", time: ::hot::time/now()}) }
            local fn (): Ticket { Ticket({id: "t1"}) }
            core-event fn (): Event { Event("ticket:created", {id: "t1"}) }
            core fn (): Str { Str(1) }
            variant fn (): Any { Result.Ok(1) }

            ::acme::other ns
            via-impl fn (): Any { Code(1) }
        "#;
        let errors = compile_and_get_type_errors(source);
        let mut names = unresolved_names(&errors);
        names.sort();
        assert_eq!(
            names,
            vec![
                "Code".to_string(),
                "EventDetail".to_string(),
                "NoSuchType".to_string()
            ],
            "Got: {:?}",
            errors
        );
    }

    /// A bare type annotation names the current namespace's type, else the
    /// core one, as the VM resolves the name: never a same-named type
    /// another namespace declares. `::billing/Event` doesn't leak into
    /// `::app`, where `Event` is the core `::hot::event/Event`.
    #[test]
    fn test_bare_annotation_ignores_other_namespace_type_of_same_name() {
        let source = r#"
            ::billing ns
            Event type { name: Str }
            own fn (e: Event): Str { e.name }

            ::app ns
            handle fn (event: Event): Str { event.type }
            wrong fn (event: Event): Str { event.name }
        "#;
        let errors = compile_and_get_type_errors(source);
        assert!(errors.is_empty(), "Got: {:?}", errors);
        let warnings = compile_and_get_warnings(source);
        let unknown_fields: Vec<(String, usize)> = warnings
            .iter()
            .filter_map(|e| match e {
                CompilerError::UnknownField {
                    field_name,
                    location,
                    ..
                } => Some((field_name.clone(), location.as_ref()?.line)),
                _ => None,
            })
            .collect();
        assert_eq!(
            unknown_fields,
            vec![("name".to_string(), 8)],
            "Only `::app/wrong` reads a field core `Event` lacks. Got: {:?}",
            warnings
        );
    }

    /// An unresolved name is reported wherever it's written, not only as
    /// a bare argument: inside Vec and Map literals, templates, cond and
    /// match arms, spreads and `do(...)`. 3.0.0 didn't check these, and a
    /// program that never evaluates the name runs, so these are warnings;
    /// a bare argument stays an error.
    #[test]
    fn test_unresolved_names_inside_literals_and_arms_are_reported() {
        let source = r#"
            ::test ns
            in-vec fn (): Vec { [::nope::b1/y()] }
            in-map fn (): Map { {a: ::nope::b2/y()} }
            in-tmpl fn (): Str { `v=${::nope::b3/y()}` }
            in-vec-local fn (): Vec { [nope-vec] }
            in-map-local fn (): Map { {a: nope-map} }
            in-tmpl-local fn (): Str { `v=${nope-tmpl}` }
            in-nested-arg fn (): Vec { [add(nope-nested, 1)] }
            in-cond fn (n: Int): Int {
              cond {
                gt(n, 0) => { nope-cond }
                => { 0 }
              }
            }
            in-fn-cond fn cond (n: Int): Int {
              gt(n, 0) => { nope-fn-cond }
              => { 0 }
            }
            in-match fn (r: Any): Str {
              match r {
                Result.Ok => { nope-match }
                Result.Err => { "e" }
              }
            }
            in-fn-match fn match (r: Any): Str {
              Result.Ok => { nope-fn-match }
              _ => { "e" }
            }
            in-spread fn (m: Map): Map { {...m, a: nope-spread} }
            in-spread-base fn (): Map { {...nope-spread-base, a: 1} }
            in-vec-spread fn (): Vec { [...nope-vec-spread] }
            in-do fn (): Int { do(nope-do) }
            top {f: ::nonexistent::pkg/some-fn}
        "#;
        let errors = compile_and_get_type_errors(source);
        assert!(
            unresolved_names(&errors).is_empty(),
            "Expected warnings, not errors. Got: {:?}",
            errors
        );
        let warnings = compile_and_get_warnings(source);
        let names = unresolved_names(&warnings);
        for expected in [
            "::nope::b1/y",
            "::nope::b2/y",
            "::nope::b3/y",
            "nope-vec",
            "nope-map",
            "nope-tmpl",
            "nope-nested",
            "nope-cond",
            "nope-fn-cond",
            "nope-match",
            "nope-fn-match",
            "nope-spread",
            "nope-spread-base",
            "nope-vec-spread",
            "nope-do",
            "::nonexistent::pkg/some-fn",
        ] {
            assert!(
                names.iter().any(|n| n == expected),
                "Expected `{}` to be reported. Got: {:?}",
                expected,
                warnings
            );
        }
        assert_eq!(names.len(), 16, "One warning per name. Got: {:?}", names);

        let bare = compile_and_get_type_errors("::test ns\nf fn (): Any { add(nope-bare, 1) }\n");
        assert_eq!(unresolved_names(&bare), vec!["nope-bare".to_string()]);
    }

    /// Names a literal, template or arm can see resolve: parameters,
    /// earlier locals, an arm's binding, lambda parameters, a binding made
    /// inside an arm, and functions.
    #[test]
    fn test_resolved_names_inside_literals_and_arms_stay_quiet() {
        let source = r#"
            ::test ns
            Shape enum { Circle(Map), Point }
            helper fn (x: Int): Int { x }
            f fn (n: Int, xs: Vec, m: Map): Any {
              local add(n, 1)
              a [n, local, helper(n), ...xs, {k: local, g: helper}]
              b {...m, t: `${local} ${helper(n)}`}
              c map(xs, (x) { {x: x, n: n} })
              d cond {
                gt(n, 0) => {
                  inner add(local, 1)
                  [inner, local]
                }
                => { [n] }
              }
              e match Shape.Circle({r: 1}) {
                Shape.Circle(payload) => { [payload, n] }
                _ => { [local] }
              }
              [a, b, c, d, e, do(local)]
            }
            g fn cond (n: Int): Vec {
              gt(n, 0) => { [n, helper(n)] }
              => { [`${n}`] }
            }
            top {f: helper, v: [helper(1)]}
        "#;
        let mut found = compile_and_get_type_errors(source);
        found.extend(compile_and_get_warnings(source));
        let names = unresolved_names(&found);
        assert!(
            names.is_empty(),
            "Expected no unresolved names. Got: {:?}",
            found
        );
    }

    /// A chain of nested `if`, `or` or `and` calls type-checks in time
    /// linear in its depth. Each level used to infer its arguments twice,
    /// so 40 levels took 2^40 steps.
    #[test]
    fn test_deeply_nested_logic_calls_check_in_linear_time() {
        let depth = 40;
        let mut if_chain = r#""other""#.to_string();
        let mut or_chain = format!("eq(x, {depth})");
        let mut and_chain = format!("eq(x, {depth})");
        let mut match_chain = "0".to_string();
        for i in (0..depth).rev() {
            if_chain = format!(r#"if(eq(x, {i}), "v{i}", {if_chain})"#);
            or_chain = format!("or(eq(x, {i}), {or_chain})");
            and_chain = format!("and(gt(x, {i}), {and_chain})");
            match_chain = format!("match x {{ {i} => {{ {i} }}\n _ => {{ {match_chain} }} }}");
        }
        let source = format!(
            "::test ns\n\
             label fn (x: Int): Str {{ {if_chain} }}\n\
             member fn (x: Int): Bool {{ {or_chain} }}\n\
             all fn (x: Int): Bool {{ {and_chain} }}\n\
             pick fn (x: Int): Int {{ {match_chain} }}\n"
        );
        let (done, finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = done.send(compile_and_get_type_errors(&source));
        });
        let errors = finished
            .recv_timeout(std::time::Duration::from_secs(120))
            .expect("type checking a 40-deep chain should finish quickly");
        assert!(errors.is_empty(), "Expected no errors. Got: {:?}", errors);
    }

    /// `or(x, {})` with `x: Any?` can be any value, so reading a field off
    /// the result doesn't warn. Each read off a closed record warns once,
    /// not once per time `or` or `if` looked at its arguments.
    #[test]
    fn test_or_with_an_any_argument_is_any_and_warns_once() {
        let source = r#"
            ::test ns
            HttpRequest ::hot::http/HttpRequest
            any-opt fn (x: Any?): Str {
              body or(x, {})
              or(body.text, "")
            }
            request fn (request: HttpRequest): Str {
              body or(request.body, {})
              or(body.text, "")
            }
            closed-or fn (): Any {
              body {a: 1}
              or(body.text, "")
            }
            closed-if fn (): Any {
              body {a: 1}
              if(true, body.other, "")
            }
        "#;
        let warnings = compile_and_get_warnings(source);
        let count = |field: &str| {
            warnings
                .iter()
                .filter(|w| matches!(w, CompilerError::UnknownField { field_name, .. } if field_name == field))
                .count()
        };
        assert_eq!(
            (count("text"), count("other")),
            (1, 1),
            "One warning per read off the closed records. Got: {:?}",
            warnings
        );
    }

    /// A cond flow's type includes every arm, the first one too, and a
    /// default arm means it is never null: `fn cond` with only a default
    /// arm has that arm's type.
    #[test]
    fn test_cond_flow_type_includes_every_arm() {
        let source = r#"
            ::test ns
            only-default fn cond (acc: Map): Map {
              => { acc }
            }
            two-arms fn cond (n: Int): Str {
              gt(n, 0) => { "pos" }
              => { "other" }
            }
            first-arm-mismatch fn cond (n: Int): Int {
              gt(n, 0) => { "pos" }
              => { "other" }
            }
        "#;
        let errors = compile_and_get_type_errors(source);
        assert!(errors.is_empty(), "Expected no errors. Got: {:?}", errors);
        let mismatched: Vec<String> = compile_and_get_warnings(source)
            .iter()
            .filter_map(|w| match w {
                CompilerError::AnnotationMismatch { name, .. } => Some(name.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            mismatched,
            vec!["::test/first-arm-mismatch".to_string()],
            "Only the function whose arms are all Str but declares Int warns"
        );
    }

    /// The first arm of a cond flow is checked like the others.
    #[test]
    fn test_first_cond_arm_is_checked() {
        let source = r#"
            ::test ns
            two fn (a: Int, b: Int): Int { add(a, b) }
            in-fn-cond fn cond (n: Int): Int {
              gt(n, 0) => { two(1) }
              => { 0 }
            }
            in-cond fn (n: Int): Int {
              cond {
                gt(n, 0) => { two(2) }
                => { 0 }
              }
            }
        "#;
        let errors = compile_and_get_type_errors(source);
        let arity_errors = errors
            .iter()
            .filter(|e| matches!(e, CompilerError::ArityMismatch { func_name, .. } if func_name.ends_with("two")))
            .count();
        assert_eq!(arity_errors, 2, "Got: {:?}", errors);
    }

    /// A wrong-arity call inside `${...}` is reported like one outside it.
    #[test]
    fn test_arity_mismatch_inside_template_is_reported() {
        let source = r#"
            ::test ns
            two-args fn (a: Int, b: Int): Str { `a=${a} b=${b}` }
            caller fn (): Str { `x ${two-args(5)}` }
            nested fn (): Str { `x ${concat("a", two-args(1, 2, 3))}` }
        "#;
        let errors = compile_and_get_type_errors(source);
        let actual: Vec<usize> = errors
            .iter()
            .filter_map(|e| match e {
                CompilerError::ArityMismatch {
                    func_name, actual, ..
                } if func_name.ends_with("two-args") => Some(*actual),
                _ => None,
            })
            .collect();
        assert_eq!(actual, vec![1, 3], "Got: {:?}", errors);
    }

    fn constraint_messages(errors: &[CompilerError], code: &str) -> Vec<String> {
        errors
            .iter()
            .filter(|e| constraint_code(e) == Some(code))
            .map(|e| e.to_string())
            .collect()
    }

    const VARIANT_TYPES: &str = r#"
        ::test ns

        Ask type { key: Str }
        Status enum { OpenAll(Vec<Ask>), NotOwed(Str), Count(Int), Rec(Ask), Either(Ask | Bid), Done }
        Bid type { key: Str, price: Int }
        Ticket type { reason: Str }

        key fn (a: Ask): Str { a.key }
        takes-status fn (s: Status): Status { s }
        takes-ask fn (a: Ask): Str { a.key }
        takes-text fn (t: Str): Str { t }
        takes-either fn (s: Status | Str): Any { s }
    "#;

    fn variant_warnings(body: &str) -> Vec<String> {
        let warnings = compile_and_get_warnings(&format!("{VARIANT_TYPES}\n{body}"));
        constraint_messages(&warnings, "variant-as-payload")
    }

    /// Inside an `Enum.Variant` arm the matched name is the variant. Code that
    /// treats it as the payload checks clean and then fails or gets a wrong
    /// value at run time.
    #[test]
    fn test_variant_used_as_its_payload_warns() {
        let cases = [
            (
                "a collection function",
                r#"f fn match (s: Status): Any {
                    Status.OpenAll => { map(s, key) }
                    _ => { [] }
                }"#,
            ),
            (
                "a function that returns a wrong value, not an error",
                r#"f fn match (s: Status): Any {
                    Status.OpenAll => { length(s) }
                    _ => { 0 }
                }"#,
            ),
            (
                "a string function",
                r#"f fn match (s: Status): Str {
                    Status.NotOwed => { uppercase(s) }
                    _ => { "" }
                }"#,
            ),
            (
                "a number function",
                r#"f fn match (s: Status): Any {
                    Status.Count => { add(s, 1) }
                    _ => { 0 }
                }"#,
            ),
            (
                "a user function",
                r#"f fn match (s: Status): Str {
                    Status.NotOwed => { takes-text(s) }
                    _ => { "" }
                }"#,
            ),
            (
                "a standalone match",
                r#"f fn (s: Status): Any {
                    match s {
                        Status.OpenAll => { map(s, key) }
                        _ => { [] }
                    }
                }"#,
            ),
            (
                "a piped value",
                r#"f fn match (s: Status): Any {
                    Status.OpenAll => { s |> map(key) }
                    _ => { [] }
                }"#,
            ),
            (
                "a declared return type",
                r#"f fn match (s: Status): Str {
                    Status.NotOwed => { s }
                    _ => { "none" }
                }"#,
            ),
            (
                "a declared return type through a standalone match",
                r#"f fn (s: Status): Str {
                    match s {
                        Status.NotOwed => { s }
                        _ => { "none" }
                    }
                }"#,
            ),
            (
                "a declared return type through `if`",
                r#"f fn match (s: Status, loud: Bool): Str {
                    Status.NotOwed => { if(loud, s, "quiet") }
                    _ => { "none" }
                }"#,
            ),
            (
                "an annotated binding",
                r#"f fn match (s: Status): Any {
                    Status.NotOwed => {
                        note "paid"
                        why: Str s
                        why
                    }
                    _ => { "none" }
                }"#,
            ),
            (
                "a value bound first",
                r#"f fn match (s: Status): Str {
                    Status.NotOwed => {
                        why s
                        uppercase(why)
                    }
                    _ => { "none" }
                }"#,
            ),
            (
                "a record field",
                r#"f fn match (s: Status): Any {
                    Status.NotOwed => { Ticket(reason: s) }
                    _ => { null }
                }"#,
            ),
            (
                "a template",
                r#"f fn match (s: Status): Str {
                    Status.NotOwed => { `why: ${s}` }
                    _ => { "none" }
                }"#,
            ),
            (
                "a comparison",
                r#"f fn match (s: Status): Bool {
                    Status.NotOwed => { eq(s, "paid") }
                    _ => { false }
                }"#,
            ),
            (
                "an arm with a binding of another name",
                r#"f fn match (s: Status): Str {
                    Status.NotOwed (why) => { `${why}: ${uppercase(s)}` }
                    _ => { "none" }
                }"#,
            ),
        ];
        for (name, body) in cases {
            let found = variant_warnings(body);
            assert_eq!(found.len(), 1, "{name}: {found:?}");
            assert!(
                found[0].contains("Status."),
                "{name} names the variant: {found:?}"
            );
        }
    }

    /// The enum and its payload type can live in another namespace.
    #[test]
    fn test_variant_used_as_its_payload_warns_across_namespaces() {
        let (errors, warnings) = compile_files(&[
            (
                "types.hot",
                r#"
                ::shop::types ns
                Line type { sku: Str }
                Order enum { Lines(Vec<Line>), Held(Str) }
                "#,
            ),
            (
                "use.hot",
                r#"
                ::shop::use ns
                ::types ::shop::types
                Order ::shop::types/Order
                count fn match (o: Order): Int {
                    Order.Lines => { length(o) }
                    _ => { 0 }
                }
                why fn match (o: ::types/Order): Str {
                    ::types/Order.Held => { o }
                    _ => { "" }
                }
                "#,
            ),
        ]);
        assert!(errors.is_empty(), "Expected no errors. Got: {:?}", errors);
        let found = constraint_messages(&warnings, "variant-as-payload");
        assert_eq!(found.len(), 2, "Got: {:?}", found);
    }

    /// The finding says what is wrong, where, and how to fix it.
    #[test]
    fn test_variant_as_payload_points_at_the_use() {
        let warnings = compile_and_get_warnings(&format!(
            "{VARIANT_TYPES}\n{}",
            r#"f fn match (s: Status): Str {
                Status.NotOwed => { s }
                _ => { "none" }
            }"#
        ));
        let finding = warnings
            .iter()
            .find(|w| constraint_code(w) == Some("variant-as-payload"))
            .expect("a variant-as-payload warning");
        let CompilerError::Constraint {
            message,
            help,
            location,
            warning,
            ..
        } = finding
        else {
            panic!("Expected a Constraint warning. Got: {finding:?}");
        };
        assert!(warning);
        assert!(message.contains("`Status.NotOwed`"), "{message}");
        assert!(message.contains("`Str`"), "{message}");
        assert!(
            help.as_deref()
                .is_some_and(|help| help.contains("Status.NotOwed (")),
            "{help:?}"
        );
        // The arm is the second line after the shared types.
        let line = VARIANT_TYPES.lines().count() + 2;
        assert_eq!(location.as_ref().map(|l| l.line), Some(line));
    }

    /// Correct code stays clean: the payload bound by the arm, a record
    /// payload read through the name, the variant passed on as the enum or to
    /// a parameter that takes anything, and a name that no longer holds the
    /// variant.
    #[test]
    fn test_variant_used_as_itself_does_not_warn() {
        let cases = [
            (
                "the bound payload",
                r#"f fn match (s: Status): Any {
                    Status.OpenAll (asks) => { map(asks, key) }
                    Status.NotOwed (why) => { uppercase(why) }
                    Status.Count (n) => { add(n, 1) }
                    _ => { null }
                }"#,
            ),
            (
                "a binding named like the subject",
                r#"f fn match (s: Status): Str {
                    Status.NotOwed (s) => { uppercase(s) }
                    _ => { "" }
                }"#,
            ),
            (
                "a record payload read through the name",
                r#"f fn match (s: Status): Str {
                    Status.Rec => { s.key }
                    _ => { "" }
                }"#,
            ),
            (
                "a record payload passed on",
                r#"f fn match (s: Status): Str {
                    Status.Rec => { takes-ask(s) }
                    _ => { "" }
                }"#,
            ),
            (
                "a union of records",
                r#"f fn match (s: Status): Str {
                    Status.Either => { s.key }
                    _ => { "" }
                }"#,
            ),
            (
                "the variant returned as the enum",
                r#"f fn match (s: Status): Status {
                    Status.NotOwed => { s }
                    _ => { Status.Done }
                }"#,
            ),
            (
                "the variant passed as the enum",
                r#"f fn match (s: Status): Status {
                    Status.NotOwed => { takes-status(s) }
                    _ => { Status.Done }
                }"#,
            ),
            (
                "a union that names the enum",
                r#"f fn match (s: Status): Any {
                    Status.NotOwed => { takes-either(s) }
                    _ => { null }
                }"#,
            ),
            (
                "parameters that take anything",
                r#"f fn match (s: Status): Any {
                    Status.NotOwed => { [to-json(s), is-type(s, Status), is-ok(s)] }
                    _ => { null }
                }"#,
            ),
            (
                "an untyped result",
                r#"f fn match (s: Status): Any {
                    Status.NotOwed => { s }
                    _ => { null }
                }"#,
            ),
            (
                "a name rebound in the arm",
                r#"f fn match (s: Status): Str {
                    Status.NotOwed => {
                        s "text"
                        uppercase(s)
                    }
                    _ => { "" }
                }"#,
            ),
            (
                "a lambda parameter of the same name",
                r#"f fn match (s: Status, xs: Vec<Str>): Any {
                    Status.NotOwed => { map(xs, (s) { uppercase(s) }) }
                    _ => { null }
                }"#,
            ),
            (
                "a union arm",
                r#"f fn match (s: Status): Any {
                    Status.OpenAll | Status.NotOwed => { s }
                    _ => { null }
                }"#,
            ),
            (
                "a type-level arm",
                r#"f fn (s: Any): Any {
                    match s {
                        Status => { to-json(s) }
                        _ => { null }
                    }
                }"#,
            ),
            (
                "a unit variant",
                r#"f fn match (s: Status): Status {
                    Status.Done => { s }
                    _ => { Status.Done }
                }"#,
            ),
            (
                "a Result arm, whose name is the payload",
                r#"f fn (r: Result): Str {
                    match r {
                        Result.Ok => { uppercase(r) }
                        Result.Err => { "failed" }
                    }
                }"#,
            ),
        ];
        for (name, body) in cases {
            let source = format!("{VARIANT_TYPES}\n{body}");
            let errors = compile_and_get_type_errors(&source);
            assert!(errors.is_empty(), "{name}: {errors:?}");
            let found = variant_warnings(body);
            assert!(found.is_empty(), "{name}: {found:?}");
        }
    }

    /// A variant keeps its enum's coercions, so narrowing the matched name
    /// must not lose them.
    #[test]
    fn test_variant_keeps_its_enums_coercions() {
        let source = format!(
            "{VARIANT_TYPES}\n{}",
            r#"
            Label type { text: Str }
            Status -> Label fn (s: Status): Label { Label(text: "status") }
            Status -> Str fn (s: Status): Str { "status" }
            takes-label fn (l: Label): Str { l.text }
            f fn match (s: Status): Str {
                Status.NotOwed => { takes-label(s) }
                _ => { "" }
            }
            g fn match (s: Status): Str {
                Status.NotOwed => { Str(s) }
                _ => { "" }
            }
            "#
        );
        let errors = compile_and_get_type_errors(&source);
        assert!(errors.is_empty(), "Got: {errors:?}");
        let warnings = compile_and_get_warnings(&source);
        let found = constraint_messages(&warnings, "variant-as-payload");
        assert!(found.is_empty(), "Got: {found:?}");
    }

    /// A type name nothing declares in a record field, a variant payload or
    /// a return annotation warns (`unresolved-type`). Code like this ran on
    /// 3.0.0, so it stays a warning.
    #[test]
    fn test_unresolved_type_in_field_payload_or_return_warns() {
        let source = r#"
            ::test ns
            Item type { name: Str }
            Order type { id: Str, customer: Custmer, items: Vec<Iteem>, ok: Vec<Item> }
            Shape enum { Circle(Circcle), Square(Item), Point }
            make fn (): Shapee { Shape.Point }
            fine fn (): Item? { null }
        "#;
        let errors = compile_and_get_type_errors(source);
        assert!(errors.is_empty(), "Expected no errors. Got: {:?}", errors);
        let warnings = compile_and_get_warnings(source);
        let found = constraint_messages(&warnings, "unresolved-type");
        for name in ["Custmer", "Iteem", "Circcle", "Shapee"] {
            assert!(
                found.iter().any(|m| m.contains(&format!("'{name}'"))),
                "Expected a warning for `{}`. Got: {:?}",
                name,
                found
            );
        }
        assert_eq!(found.len(), 4, "Got: {:?}", found);
    }

    /// `Enum.Variant` naming a variant its enum doesn't declare warns
    /// (`unknown-variant`), as does a match arm naming one (the arm never
    /// matches). Evaluating the reference fails at run time, but a
    /// program that never evaluates it ran on 3.0.0. Variants enrolled by
    /// an arrow, and references through an alias or a var import, resolve.
    #[test]
    fn test_unknown_enum_variants_warn() {
        let files = [
            (
                "/app/a.hot",
                r#"
                ::app::a ns
                Dir enum { Up, Down }
                Animal enum open { Dog, Cat }
                Bird type { name: Str }
                Bird -> Animal.Bird
                Shape enum { Circle(Map), Point }

                bad-closed fn (): Dir { Dir.Upp }
                bad-call fn (): Shape { Shape.Circel({r: 1}) }
                bad-open fn (): Animal { Animal.Catt }
                good fn (): Vec { [Dir.Up, Animal.Bird, Shape.Circle({r: 1}), Shape.Point] }

                lab fn match (x: Dir): Str {
                    Dir.Up => { "u" }
                    Dir.Dwn => { "d" }
                    _ => { "?" }
                }
                lab2 fn (x: Animal): Str {
                    match x {
                        Animal.Bird => { "b" }
                        Animal.Dgo => { "d" }
                        _ => { "?" }
                    }
                }
                fine fn match (x: Dir): Str {
                    Dir.Up => { "u" }
                    Dir.Down => { "d" }
                }
                "#,
            ),
            (
                "/app/b.hot",
                r#"
                ::app::b ns
                ::a ::app::a
                Dir ::app::a/Dir
                bad-alias fn (): Any { ::a/Dir.Lft }
                bad-import fn (): Any { Dir.Rgt }
                good-alias fn (): Any { [::a/Dir.Up, Dir.Down, ::app::a/Animal.Bird] }
                "#,
            ),
        ];
        let (errors, warnings) = compile_files(&files);
        assert!(errors.is_empty(), "Expected no errors. Got: {:?}", errors);
        let found = constraint_messages(&warnings, "unknown-variant");
        for expected in [
            "`Dir` has no variant `Upp` (its variants: Down, Up)",
            "`Shape` has no variant `Circel`",
            "`Animal` has no variant `Catt`",
            "`Dir` has no variant `Dwn` (its variants: Down, Up), so this arm never matches",
            "`Animal` has no variant `Dgo`",
            "`Dir` has no variant `Lft`",
            "`Dir` has no variant `Rgt`",
        ] {
            assert!(
                found.iter().any(|m| m.contains(expected)),
                "Expected `{}`. Got: {:?}",
                expected,
                found
            );
        }
        assert_eq!(found.len(), 7, "Got: {:?}", found);
    }

    // `list-files` gives each file's metadata, not its path. An untyped binding
    // takes the type the callee declares.
    #[test]
    fn test_list_files_is_declared_as_a_vec_of_file_meta() {
        let as_meta = r#"
            ::test ns

            keep fn (files: Vec<::hot::file/FileMeta>): Any { files }

            files ::hot::file/list-files("uploads/")
            kept keep(files)
        "#;
        let errors = compile_and_get_type_errors(as_meta);
        assert!(
            errors.is_empty(),
            "A Vec<FileMeta> parameter takes `list-files`'s result. Got: {:?}",
            errors
        );

        let as_paths = r#"
            ::test ns

            keep fn (paths: Vec<Str>): Any { paths }

            files ::hot::file/list-files("uploads/")
            kept keep(files)
        "#;
        let errors = compile_and_get_type_errors(as_paths);
        assert!(
            errors
                .iter()
                .any(|error| matches!(error, CompilerError::TypeMismatch { .. })),
            "A Vec<Str> parameter doesn't take `list-files`'s result. Got: {:?}",
            errors
        );
    }

    /// A spread's length is only known at runtime, so it can fill any
    /// parameters, typed ones and rest parameters alike.
    #[test]
    fn test_spread_fills_typed_parameters() {
        let source = r#"
            ::test ns
            two fn (a: Int, b: Int): Int { add(a, b) }
            rest fn (a: Int, ...more: Int): Int { a }
            xs [1, 2, 3]
            a add(...xs)
            b add(1, 2, ...xs)
            c add(...xs, 1, ...xs)
            d two(...xs)
            e two(1, ...xs)
            f rest(...xs)
            g rest(1, 2, ...xs)
            h eq(1, ...xs)
            i lt(...xs)
            j max(...xs)
        "#;
        let errors = compile_and_get_type_errors(source);
        assert!(errors.is_empty(), "Got: {:?}", errors);
    }

    /// The arguments before a spread keep their positions, and a call that
    /// writes too many fails whatever the spread holds.
    #[test]
    fn test_spread_keeps_what_is_known() {
        let wrong_type = compile_and_get_type_errors(
            r#"
            ::test ns
            xs [1, 2]
            bad add("a", ...xs)
        "#,
        );
        assert!(
            wrong_type
                .iter()
                .any(|e| matches!(e, CompilerError::TypeMismatch { .. })),
            "Got: {:?}",
            wrong_type
        );
        let too_many = compile_and_get_type_errors(
            r#"
            ::test ns
            two fn (a: Int, b: Int): Int { add(a, b) }
            xs [1, 2]
            bad two(1, 2, 3, ...xs)
        "#,
        );
        assert!(
            too_many
                .iter()
                .any(|e| matches!(e, CompilerError::ArityMismatch { .. })),
            "Got: {:?}",
            too_many
        );
    }

    /// A spread can reach any overload, so its call has the type of them all:
    /// `add(...xs)` may be a Dec, though `add()` is an Int.
    #[test]
    fn test_spread_call_has_the_type_of_every_overload() {
        let source = r#"
            ::test ns
            takes-str fn (v: Str): Str { v }
            takes-int fn (v: Int): Int { v }
            xs [1.5, 2.5]
            as-str takes-str(add(...xs))
            as-int takes-int(add(...xs))
        "#;
        let errors = compile_and_get_type_errors(source);
        let found: Vec<String> = errors
            .iter()
            .filter(|e| matches!(e, CompilerError::TypeMismatch { .. }))
            .map(|e| format!("{e:?}"))
            .collect();
        // An Int parameter takes the Dec when it is whole, as `4.0` is.
        assert_eq!(found.len(), 1, "Got: {:?}", errors);
        assert!(
            found[0].contains("expected Str, got Int | Dec"),
            "{found:?}"
        );
    }

    /// A rest parameter checks every argument it takes, not only its first.
    #[test]
    fn test_rest_parameter_checks_every_argument() {
        for call in [
            r#"add(1, 2, 3, "a")"#,
            r#"add(1, 2, 3, 4, 5, "a")"#,
            r#"lt(1, 2, 3, "a")"#,
        ] {
            let source = format!("::test ns\nbad {call}\n");
            let errors = compile_and_get_type_errors(&source);
            assert!(
                errors
                    .iter()
                    .any(|e| matches!(e, CompilerError::TypeMismatch { .. })),
                "{call} got: {errors:?}"
            );
        }
    }

    /// Int arguments keep an Int result at every count, as `slice` needs.
    #[test]
    fn test_variadic_math_keeps_int_results() {
        let source = r#"
            ::test ns
            takes-int fn (v: Int): Int { v }
            a takes-int(add())
            b takes-int(add(1))
            c takes-int(add(1, 2))
            d takes-int(add(1, 2, 3))
            e takes-int(add(1, 2, 3, 4, 5))
            f takes-int(sub(1))
            g takes-int(sub(5, 2, 1))
        "#;
        let errors = compile_and_get_type_errors(source);
        assert!(errors.is_empty(), "Got: {:?}", errors);
    }

    /// The counts variadic math doesn't take are still compile errors.
    #[test]
    fn test_variadic_math_keeps_its_minimum_arity() {
        for call in [
            "sub()", "div()", "div(5)", "max()", "min()", "lt()", "eq()", "ne()",
        ] {
            let source = format!("::test ns\nbad {call}\n");
            let errors = compile_and_get_type_errors(&source);
            assert!(
                errors
                    .iter()
                    .any(|e| matches!(e, CompilerError::ArityMismatch { .. })),
                "{call} got: {errors:?}"
            );
        }
    }
}

/// Regression tests for the 2026-12-01 type checker review, stream static-a:
/// the type registry keyed by qualified name, nominal constructor results,
/// variant types, union exhaustiveness, and VM-aligned overload choice.
#[cfg(test)]
mod type_checker_review_static_a {
    use super::*;

    fn type_mismatches(errors: &[CompilerError]) -> Vec<String> {
        errors
            .iter()
            .filter_map(|e| match e {
                CompilerError::TypeMismatch { message, .. } => Some(message.clone()),
                _ => None,
            })
            .collect()
    }

    fn warning_codes(warnings: &[CompilerError]) -> Vec<&'static str> {
        warnings
            .iter()
            .filter_map(|w| match w {
                CompilerError::Constraint {
                    code,
                    warning: true,
                    ..
                } => Some(*code),
                _ => None,
            })
            .collect()
    }

    fn unresolved_types(errors: &[CompilerError]) -> Vec<String> {
        errors
            .iter()
            .filter_map(|e| match e {
                CompilerError::UnresolvedType { type_name, .. } => Some(type_name.clone()),
                _ => None,
            })
            .collect()
    }

    fn non_exhaustive(errors: &[CompilerError]) -> Vec<(String, Vec<String>)> {
        errors
            .iter()
            .filter_map(|e| match e {
                CompilerError::NonExhaustiveMatch {
                    enum_name,
                    missing_variants,
                    ..
                } => Some((enum_name.clone(), missing_variants.clone())),
                _ => None,
            })
            .collect()
    }

    /// S-B3: a bare type name declared only in another namespace, not
    /// imported, doesn't resolve (the VM fails on it too). It isn't `Any`.
    #[test]
    fn s_b3_foreign_bare_type_name_is_unresolved() {
        let (errors, _) = compile_files(&[
            ("a.hot", "::demo::a ns\nItem type { name: Str }\n"),
            (
                "b.hot",
                "::demo::b ns\nf fn (i: Item): Str { \"x\" }\nr f({name: 5})\n",
            ),
        ]);
        assert!(
            unresolved_types(&errors).iter().any(|t| t == "Item"),
            "Got: {errors:?}"
        );
        // Imported, the same name resolves.
        let (errors, _) = compile_files(&[
            ("a.hot", "::demo::a ns\nItem type { name: Str }\n"),
            (
                "b.hot",
                "::demo::b ns\n::a ::demo::a\nItem ::a/Item\nf fn (i: Item): Str { i.name }\nr f(Item({name: \"x\"}))\n",
            ),
        ]);
        assert!(unresolved_types(&errors).is_empty(), "Got: {errors:?}");
    }

    /// S-B4: a type declared in a function body is that function's alone,
    /// as at run time: a sibling function can't name it, and the error
    /// names it as written.
    #[test]
    fn s_b4_fn_local_type_stays_in_its_function() {
        let source = r#"
            ::demo::n ns
            f fn (): Int {
              Local type { x: Int }
              p Local({x: 1})
              p.x
            }
            mk fn (): Any { Local({x: 2}) }
            r mk()
        "#;
        let errors = compile_and_get_type_errors(source);
        let text = format!("{errors:?}");
        assert!(
            !errors.is_empty() && text.contains("'Local'") && !text.contains('@'),
            "Got: {errors:?}"
        );
    }

    /// S-B1/S-B2: two namespaces declaring `User` are two types. A
    /// parameter of one doesn't take the other.
    #[test]
    fn s_b1_homonym_types_in_other_namespaces_differ() {
        let (errors, _) = compile_files(&[
            ("b.hot", "::demo::b ns\nUser type { id: Int }\n"),
            (
                "a.hot",
                "::demo::a ns\nUser type { name: Str }\nshow fn (u: User): Str { u.name }\n",
            ),
            (
                "m.hot",
                "::demo::m ns\n::a ::demo::a\n::b ::demo::b\nmk fn (): ::b/User { ::b/User({id: 1}) }\nx: ::b/User mk()\nr ::a/show(x)\n",
            ),
        ]);
        assert!(
            !type_mismatches(&errors).is_empty(),
            "Expected ::b/User to be rejected for ::a/User. Got: {errors:?}"
        );
    }

    /// S-B2: an enum's variants belong to that enum, not a homonym in
    /// another namespace.
    #[test]
    fn s_b2_homonym_enum_variants_differ() {
        let (errors, _) = compile_files(&[
            ("b.hot", "::demo::b ns\nShape enum { Label(Str) }\n"),
            (
                "a.hot",
                "::demo::a ns\nShape enum { Circle(Int) }\narea fn (s: Shape): Int { match s { Shape.Circle(r) => r } }\n",
            ),
            (
                "m.hot",
                "::demo::m ns\n::a ::demo::a\n::b ::demo::b\nr ::a/area(::b/Shape.Label(\"x\"))\n",
            ),
        ]);
        assert!(!type_mismatches(&errors).is_empty(), "Got: {errors:?}");
    }

    /// S-A1: a constructor's result is that type. `Paid(...)` isn't a
    /// `Draft`, even with every field `Draft` declares.
    #[test]
    fn s_a1_constructed_struct_is_nominal() {
        let source = r#"
            ::demo::x ns
            Draft type { id: Int, total: Int }
            Paid type { id: Int, total: Int, receipt: Str }
            echo fn (order: Draft): Draft { order }
            e echo(Paid({id: 2, total: 0, receipt: "r"}))
        "#;
        let errors = compile_and_get_type_errors(source);
        let found = type_mismatches(&errors);
        assert_eq!(found.len(), 1, "Got: {errors:?}");
        // The diagnostic names the type, not its fields.
        assert!(found[0].contains("Paid"), "Got: {found:?}");
    }

    /// S-A1: a plain map still fits a struct parameter structurally.
    #[test]
    fn s_a1_plain_map_still_fits_struct_param() {
        let source = r#"
            ::demo::x ns
            Draft type { id: Int, total: Int }
            echo fn (order: Draft): Draft { order }
            e echo({id: 2, total: 0})
            d echo(Draft({id: 2, total: 0}))
        "#;
        let errors = compile_and_get_type_errors(source);
        assert!(errors.is_empty(), "Got: {errors:?}");
    }

    /// S-A2: an annotation contradicting a user type's inferred value
    /// warns, as it does for built-ins.
    #[test]
    fn s_a2_annotation_mismatch_for_user_types() {
        let source = r#"
            ::demo::x ns
            Draft type { id: Int }
            Paid type { id: Int, amount: Int }
            mk fn (): Paid { Paid({id: 1, amount: 2}) }
            d: Draft mk()
        "#;
        let warnings = compile_and_get_warnings(source);
        let errors = compile_and_get_type_errors(source);
        assert!(
            !warnings.is_empty() || !errors.is_empty(),
            "Expected the `Draft` annotation on a `Paid` value to be reported"
        );
    }

    /// S-A3: `Shape.Circle` is its own type: it fits `Shape`, but not a
    /// sibling variant.
    #[test]
    fn s_a3_variant_types() {
        let source = r#"
            ::demo::x ns
            Shape enum { Circle(Int), Square(Int) }
            area fn (s: Shape): Int { 1 }
            circle-only fn (c: Shape.Circle): Int { 1 }
            a area(Shape.Circle(1))
            b circle-only(Shape.Circle(1))
            c circle-only(Shape.Square(1))
        "#;
        let errors = compile_and_get_type_errors(source);
        let found = type_mismatches(&errors);
        assert_eq!(found.len(), 1, "Only `c` is wrong. Got: {errors:?}");
    }

    /// S-A3: a match over a variant subject needs only that variant's arm.
    #[test]
    fn s_a3_variant_subject_needs_only_its_arm() {
        let source = r#"
            ::demo::x ns
            Shape enum { Circle(Int), Square(Int) }
            f fn match (c: Shape.Circle): Int {
              Shape.Circle(r) => { r }
            }
        "#;
        let errors = compile_and_get_type_errors(source);
        assert!(non_exhaustive(&errors).is_empty(), "Got: {errors:?}");
    }

    /// S-D2: arms naming another enum's variants don't cover the subject,
    /// and warn that they never match.
    #[test]
    fn s_d2_other_enum_arms_dont_cover() {
        let source = r#"
            ::demo::x ns
            Dir enum { Up, Down }
            Way enum { Up, Down }
            f fn match (d: Dir): Str {
              Way.Up => { "up" }
              Way.Down => { "down" }
            }
        "#;
        let errors = compile_and_get_type_errors(source);
        assert!(!non_exhaustive(&errors).is_empty(), "Got: {errors:?}");
        let warnings = compile_and_get_warnings(source);
        assert!(
            warning_codes(&warnings).contains(&"arm-never-matches"),
            "Got: {warnings:?}"
        );
    }

    /// S-D3: a union of structs needs every member or a `_`.
    #[test]
    fn s_d3_union_of_structs_is_checked_for_exhaustiveness() {
        let missing = r#"
            ::demo::x ns
            Draft type { id: Int }
            Paid type { id: Int, amount: Int }
            Shipped type { id: Int, carrier: Str }
            Order type Draft | Paid | Shipped
            f fn match (o: Order): Str {
              Draft => { "draft" }
              Paid => { "paid" }
            }
        "#;
        let errors = compile_and_get_type_errors(missing);
        let found = non_exhaustive(&errors);
        assert_eq!(found.len(), 1, "Got: {errors:?}");
        assert_eq!(found[0].1, vec!["Shipped".to_string()]);

        let covered = r#"
            ::demo::x ns
            Draft type { id: Int }
            Paid type { id: Int, amount: Int }
            Order type Draft | Paid
            f fn match (o: Order): Str {
              Draft => { "draft" }
              Paid => { "paid" }
            }
            g fn match (o: Order): Str {
              Draft => { "draft" }
              _ => { "other" }
            }
        "#;
        let errors = compile_and_get_type_errors(covered);
        assert!(non_exhaustive(&errors).is_empty(), "Got: {errors:?}");
    }

    /// S-D6: a payload-type arm on an enum subject never matches: the
    /// subject is the variant, not its payload.
    #[test]
    fn s_d6_payload_type_arm_never_matches() {
        let source = r#"
            ::demo::x ns
            Circle type { radius: Int }
            Shape enum { Circle(Circle), Point }
            f fn match (s: Shape): Str {
              Circle => { "circle" }
              _ => { "other" }
            }
        "#;
        let warnings = compile_and_get_warnings(source);
        assert!(
            warning_codes(&warnings).contains(&"arm-never-matches"),
            "Got: {warnings:?}"
        );
    }

    /// S-C1: a pipe's value is checked as the callee's first argument.
    #[test]
    fn s_c1_piped_value_is_checked() {
        let source = r#"
            ::demo::x ns
            double fn (n: Int): Int { mul(n, 2) }
            r "abc" |> double()
        "#;
        let errors = compile_and_get_type_errors(source);
        assert!(!type_mismatches(&errors).is_empty(), "Got: {errors:?}");

        let ok = r#"
            ::demo::x ns
            double fn (n: Int): Int { mul(n, 2) }
            r 2 |> double()
        "#;
        let errors = compile_and_get_type_errors(ok);
        assert!(errors.is_empty(), "Got: {errors:?}");
    }

    /// S-C2: overloads none of which takes the call get one error naming
    /// the argument types, not one per overload.
    #[test]
    fn s_c2_one_error_when_no_overload_fits() {
        let source = r#"
            ::demo::x ns
            f fn
              (a: Int, b: Int): Int { 1 },
              (a: Str, b: Str): Int { 2 }
            r f(1, "x")
        "#;
        let errors = compile_and_get_type_errors(source);
        let found = type_mismatches(&errors);
        assert_eq!(found.len(), 1, "Got: {errors:?}");
        assert!(found[0].contains("No overload"), "Got: {found:?}");
    }

    /// S-C2: the result is the overload the VM picks: the exact match
    /// beats an `Any` parameter.
    #[test]
    fn s_c2_result_follows_the_vm_choice() {
        let source = r#"
            ::demo::x ns
            f fn
              (a: Any): Str { "any" },
              (a: Int): Int { 1 }
            takes-int fn (n: Int): Int { n }
            r takes-int(f(1))
        "#;
        let errors = compile_and_get_type_errors(source);
        assert!(errors.is_empty(), "Got: {errors:?}");
    }

    /// S-C8: overloads of one arity that defer different parameters warn.
    #[test]
    fn s_c8_mixed_lazy_overloads_warn() {
        let source = r#"
            ::demo::x ns
            f fn
              (a: Str): Str { a },
              (lazy a: Int): Str { "int" }
        "#;
        let warnings = compile_and_get_warnings(source);
        assert!(
            warning_codes(&warnings).contains(&"mixed-lazy-overloads"),
            "Got: {warnings:?}"
        );
    }

    /// S-C10: a variadic overload the count fits may run, so its return
    /// type counts too: disagreeing returns don't type the binding.
    #[test]
    fn s_c10_variadic_overload_return_counts() {
        let source = r#"
            ::demo::x ns
            f fn
              (a: Int): Str { "int" },
              (...xs: Str): Int { 1 }
            takes-int fn (n: Int): Int { n }
            s "a"
            r f(s)
            t takes-int(r)
        "#;
        let errors = compile_and_get_type_errors(source);
        assert!(errors.is_empty(), "Got: {errors:?}");
    }

    /// S-C11: an `Any` argument doesn't pick the narrow `(...Int) -> Int`
    /// form of math built-ins.
    #[test]
    fn s_c11_any_argument_keeps_broad_math_result() {
        let source = r#"
            ::demo::x ns
            id fn (x) { x }
            takes-dec fn (d: Dec): Dec { d }
            x id(1.5)
            y add(x, 1)
            z takes-dec(y)
        "#;
        let errors = compile_and_get_type_errors(source);
        assert!(errors.is_empty(), "Got: {errors:?}");
    }

    /// S-B3: an unresolved type in a signature is reported once, not once
    /// per pass over the signature.
    #[test]
    fn s_b3_unresolved_type_reported_once() {
        let source = "::demo::b ns\nf fn (i: Nope): Int { 1 }\nr f(42)\n";
        let errors = compile_and_get_type_errors(source);
        assert_eq!(unresolved_types(&errors), vec!["Nope".to_string()]);
    }

    /// S-A2: a field read off an enum value isn't the enum: annotating
    /// the result with the field's type doesn't warn.
    #[test]
    fn s_a2_field_read_off_enum_value_is_not_the_enum() {
        let source = r#"
            ::demo::x ns
            Media enum open { Clip(Map) }
            seconds fn (m: Media): Dec? { m.duration }
        "#;
        let warnings = compile_and_get_warnings(source);
        assert!(
            !warnings
                .iter()
                .any(|w| matches!(w, CompilerError::AnnotationMismatch { .. })),
            "Got: {warnings:?}"
        );
    }

    /// S-C1: a piped literal is checked by a constructor, and a piped
    /// record builds the constructor's type.
    #[test]
    fn s_c1_piped_constructor_argument_is_checked() {
        let source = r#"
            ::demo::x ns
            Meters type Int
            b "abc" |> Meters()
        "#;
        let errors = compile_and_get_type_errors(source);
        assert_eq!(type_mismatches(&errors).len(), 1, "Got: {errors:?}");

        let source = r#"
            ::demo::x ns
            Draft type { id: Int }
            Paid type { id: Int, total: Int }
            ship fn (o: Paid): Int { o.total }
            r {id: 1} |> Draft() |> ship()
        "#;
        let errors = compile_and_get_type_errors(source);
        assert_eq!(type_mismatches(&errors).len(), 1, "Got: {errors:?}");
    }

    /// S-C1: a piped `null` is checked against the first parameter, as a
    /// written one is: a warning in a function body.
    #[test]
    fn s_c1_piped_null_warns_for_non_nullable_param() {
        let source = r#"
            ::demo::x ns
            need fn (s: Str): Str { s }
            g fn (): Str { null |> need() }
        "#;
        let warnings = compile_and_get_warnings(source);
        assert!(
            warning_codes(&warnings).contains(&"null-for-non-nullable"),
            "Got: {warnings:?}"
        );
    }

    /// S-C1: `x |> eq("lit")` compares the piped value with the literal.
    #[test]
    fn s_c1_piped_literal_comparison_is_checked() {
        let source = r#"
            ::demo::x ns
            Level type "low" | "high"
            is-mid fn (l: Level): Bool { l |> eq("mid") }
        "#;
        let warnings = compile_and_get_warnings(source);
        assert!(
            warning_codes(&warnings).contains(&"impossible-comparison"),
            "Got: {warnings:?}"
        );
    }

    /// S-C2: overloads tied on the arguments warn, as the VM's choice then
    /// rests on declaration order.
    #[test]
    fn s_c2_ambiguous_overloads_warn() {
        let source = r#"
            ::demo::x ns
            A type { a: Int }
            f fn
              (x: A, y: Any): Str { "a-any" },
              (x: Any, y: A): Int { 1 }
            r f(A({a: 1}), A({a: 2}))
        "#;
        let warnings = compile_and_get_warnings(source);
        assert!(
            warning_codes(&warnings).contains(&"ambiguous-overload"),
            "Got: {warnings:?}"
        );
    }

    /// S-C2: the checker ranks overloads as the VM does, so a call the VM
    /// settles doesn't warn: a Map literal is a `Map` before it is a record,
    /// and a union naming the argument's type beats a conversion.
    #[test]
    fn s_c2_overloads_the_vm_settles_do_not_warn() {
        let source = r#"
            ::demo::x ns
            User type { id: Int }
            f fn
              (x: Map): Str { "map" },
              (x: User): Int { 1 }
            r f({id: 1})
            g fn
              (x: Int | Str): Str { "union" },
              (x: Dec): Int { 1 }
            s g(1)
        "#;
        let warnings = compile_and_get_warnings(source);
        assert!(
            !warning_codes(&warnings).contains(&"ambiguous-overload"),
            "Got: {warnings:?}"
        );
    }

    /// A top-level value's block or `serial`/`parallel` flow binds into the
    /// namespace at run time, as a block in a function body binds into the
    /// body, while a `match` or `cond` arm is a scope of its own.
    #[test]
    fn top_level_bindings_scope_as_the_runtime_does() {
        let source = r#"
            ::demo::x ns
            need fn (s: Str): Str { s }
            n "hello"
            r serial { n 5 add(n, 1) }
            a need(n)
        "#;
        let errors = compile_and_get_type_errors(source);
        assert_eq!(type_mismatches(&errors).len(), 1, "Got: {errors:?}");

        let source = r#"
            ::demo::x ns
            need fn (s: Str): Str { s }
            n "hello"
            k 3
            r match k { Int => { n 5  n } _ => { 0 } }
            r2 cond { true => { n 10 n } }
            a need(n)
        "#;
        let errors = compile_and_get_type_errors(source);
        assert!(errors.is_empty(), "Got: {errors:?}");
    }

    /// An argument of unknown type leaves an overloaded built-in's result
    /// unknown when its overloads return different types, and an element of
    /// a Vec of several types is unknown: neither is checked as a union.
    #[test]
    fn unknown_results_are_not_checked_as_unions() {
        let source = r#"
            ::demo::x ns
            need-int fn (a: Int): Int { a }
            takes-str fn (s: Str): Str { s }
            id fn (x) { x }
            d id(1)
            y add(d, 1)
            a need-int(y)
            v [1, "a"]
            b takes-str(v[1])
        "#;
        let errors = compile_and_get_type_errors(source);
        assert!(errors.is_empty(), "Got: {errors:?}");
    }

    /// S-E3: a named alias of a union with literal members (`Lvl type Level
    /// | Null`) checks a literal as the union written inline does.
    #[test]
    fn s_e3_named_alias_of_a_literal_union_checks_literals() {
        let source = r#"
            ::demo::x ns
            Level type "low" | "high"
            Lvl type Level | Null
            Lvl3 type Level | Int
            g fn (x: Lvl): Int { 1 }
            a g("medium")
            b g("low")
            c g(null)
            v: Lvl3 "medium"
            w: Lvl3 5
        "#;
        let errors = compile_and_get_type_errors(source);
        assert_eq!(errors.len(), 2, "Got: {errors:?}");
    }

    /// A literal is reported against a refinement or literal union only
    /// when no overload of the call takes it: the VM runs `(x: Int)` for
    /// `-5` and `(x: Str)` for `"kiwi"`.
    #[test]
    fn literal_checks_follow_overload_dispatch() {
        let source = r#"
            ::demo::x ns
            Pos type Int where gt(%, 0)
            Fruit type "apple" | "banana"
            h1 fn
              (x: Pos): Str { "pos" },
              (x: Int): Str { "int" }
            a h1(-5)
            h2 fn
              (x: Fruit): Str { "fruit" },
              (x: Str): Str { "str" }
            b h2("kiwi")
        "#;
        let errors = compile_and_get_type_errors(source);
        assert!(errors.is_empty(), "Got: {errors:?}");

        let source = r#"
            ::demo::x ns
            Pos type Int where gt(%, 0)
            h1 fn
              (x: Pos): Str { "pos" },
              (x: Str): Str { "str" }
            a h1(-5)
        "#;
        let errors = compile_and_get_type_errors(source);
        assert_eq!(errors.len(), 1, "no overload takes -5: {errors:?}");
    }

    /// S-A3: a record-payload variant keeps the fields its constructor is
    /// given, as a struct does, so reading them doesn't warn.
    #[test]
    fn s_a3_variant_keeps_constructor_fields() {
        let source = r#"
            ::demo::x ns
            Image type { file: Str, width: Int? }
            Media enum open { Image(Image) }
            m Media.Image({file: "f", prompt: "p"})
            p m.prompt
            w m.width
            t Media.Image(Image({file: "f", width: 1, prompt: "q"}))
            q t.prompt
        "#;
        let warnings = compile_and_get_warnings(source);
        assert!(
            !warning_codes(&warnings).contains(&"unknown-field")
                && !warnings
                    .iter()
                    .any(|w| matches!(w, CompilerError::UnknownField { .. })),
            "Got: {warnings:?}"
        );
    }

    /// S-A3: arms for a variant subject's sibling variants don't warn: the
    /// subject is often a binding the code goes on to vary.
    #[test]
    fn s_a3_sibling_variant_arms_dont_warn() {
        let source = r#"
            ::demo::x ns
            Dir enum { Up, Down }
            d Dir.Up
            r match d {
                Dir.Up => { "up" }
                Dir.Down => { "down" }
            }
        "#;
        let warnings = compile_and_get_warnings(source);
        assert!(
            !warning_codes(&warnings).contains(&"arm-never-matches"),
            "Got: {warnings:?}"
        );
    }

    /// S-B2: an arrow through a namespace alias enrolls its variant in that
    /// namespace's open enum, whichever namespace is registered first.
    #[test]
    fn s_b2_arrow_through_alias_enrolls_variant() {
        let (errors, warnings) = compile_files(&[
            (
                "a.hot",
                "::demo::app ns\n::reg ::demo::app::registry\nCompat type { name: Str }\nCompat -> ::reg/Provider.Compat\np ::reg/Provider.Compat({name: \"x\"})\n",
            ),
            (
                "b.hot",
                "::demo::app::registry ns\nBuiltin type { name: Str }\nProvider enum open { Builtin(Builtin) }\n",
            ),
        ]);
        assert!(errors.is_empty(), "Got: {errors:?}");
        assert!(
            !warning_codes(&warnings).contains(&"unknown-variant"),
            "Got: {warnings:?}"
        );
    }
}

/// Regressions from the December 2026 static checker review (calls,
/// constructors, matches, annotations and inference).
#[cfg(test)]
mod static_review_regressions {
    use super::*;

    /// Compile `source` once and return its error and warning codes.
    fn codes(source: &str) -> (Vec<&'static str>, Vec<&'static str>) {
        let program = parser::parse_hot(source).expect("parse");
        let mut program = build_program_with_hot_std(program);
        let mut compiler = Compiler::new();
        let errors = match compiler.compile_program(&mut program) {
            Ok(()) => vec![],
            Err(errors) => errors.errors,
        };
        let warnings = compiler.diagnostics().warnings.clone();
        (
            errors.iter().map(CompilerError::code).collect(),
            warnings.iter().map(CompilerError::code).collect(),
        )
    }

    fn errors_of(source: &str) -> Vec<CompilerError> {
        compile_and_get_type_errors(source)
    }

    fn count(codes: &[&str], code: &str) -> usize {
        codes.iter().filter(|c| **c == code).count()
    }

    // S-C3: constructor calls are checked against the declared fields and
    // the custom constructors' own signatures.
    #[test]
    fn test_constructor_arguments_are_checked() {
        let (errors, _) = codes(
            r#"
            ::test ns
            Money type fn (c: Int): Money { {cents: c} }
            Money type { cents: Int }
            Shipped type { id: Str, receipt: Str }
            a Money("str")
            b Money(1, 2)
            c Shipped({id: "x"})
            "#,
        );
        assert_eq!(count(&errors, "type-mismatch"), 1, "{errors:?}");
        assert_eq!(count(&errors, "arity-mismatch"), 1, "{errors:?}");
        assert_eq!(count(&errors, "missing-field"), 1, "{errors:?}");

        let (errors, _) = codes(
            r#"
            ::test ns
            T type { a: Int }
            T type fn (a: Int): T { T({a: a}) }
            y T(1, 2, 3)
            ok T(1)
            ok2 T({a: 1})
            "#,
        );
        assert_eq!(errors, vec!["arity-mismatch"]);
    }

    // S-C3: inside a type's own custom constructor, a call of the type is
    // its default constructor.
    #[test]
    fn test_constructor_body_calls_the_default_constructor() {
        let (errors, _) = codes(
            r#"
            ::test ns
            Lbl type Str
            Lbl type fn (a: Int, b: Int): Lbl { Lbl("x") }
            v Lbl(1, 2)
            "#,
        );
        assert!(errors.is_empty(), "{errors:?}");
    }

    // S-C4: custom constructor bodies are checked like function bodies.
    #[test]
    fn test_constructor_bodies_are_checked() {
        let (errors, _) = codes(
            r#"
            ::test ns
            need-int fn (i: Int): Int { i }
            Money type fn (c: Int): Money { {cents: need-int(1, 2), y: need-int("s")} }
            Money type { cents: Int }
            "#,
        );
        assert_eq!(count(&errors, "arity-mismatch"), 1, "{errors:?}");
        assert_eq!(count(&errors, "type-mismatch"), 1, "{errors:?}");

        let (errors, warnings) = codes(
            r#"
            ::test ns
            Money type fn (cents: Int): Money { "notmoney" }
            Money type { cents: Int }
            "#,
        );
        assert!(errors.is_empty(), "{errors:?}");
        assert!(warnings.contains(&"annotation-mismatch"), "{warnings:?}");
    }

    // S-C5: variant payloads are checked against the declared payload type.
    #[test]
    fn test_variant_payloads_are_checked() {
        let (errors, _) = codes(
            r#"
            ::test ns
            Shipped type { id: Str, receipt: Str }
            E enum { A(Int), S(Shipped), B }
            a E.A("str")
            s E.S({id: "x"})
            s2 E.S({id: 1, receipt: "r"})
            b E.B(1)
            v E.A(5)
            w E.S({id: "x", receipt: "r"})
            "#,
        );
        assert_eq!(count(&errors, "type-mismatch"), 2, "{errors:?}");
        assert_eq!(count(&errors, "missing-field"), 1, "{errors:?}");
        assert_eq!(count(&errors, "arity-mismatch"), 1, "{errors:?}");
    }

    // S-C6: every spelling of a conversion takes one argument, and the
    // missing-implementation check doesn't depend on the spelling.
    #[test]
    fn test_conversion_calls_follow_one_rule() {
        for call in [
            r#"::hot::type/Int("12", 5)"#,
            r#"::t/Int("12", 5)"#,
            "Int(1, 2)",
        ] {
            let source = format!("::test ns\n::t ::hot::type\na {call}\n");
            let (errors, _) = codes(&source);
            assert_eq!(errors, vec!["arity-mismatch"], "{call}");
        }
        for call in ["Int(Draft({id: 1}))", "::t/Int(Draft({id: 1}))"] {
            let source =
                format!("::test ns\n::t ::hot::type\nDraft type {{ id: Int }}\na {call}\n");
            let (errors, _) = codes(&source);
            assert_eq!(errors, vec!["missing-type-implementation"], "{call}");
        }
        // Every value converts to a `Str`, and a struct to a `Map`.
        for call in [
            "Str(Draft({id: 1}))",
            "::hot::type/Str(Draft({id: 1}))",
            "Map(Draft({id: 1}))",
        ] {
            let source = format!("::test ns\nDraft type {{ id: Int }}\na {call}\n");
            let (errors, _) = codes(&source);
            assert!(errors.is_empty(), "{call}: {errors:?}");
        }
        // Later arguments are inferred, so their calls are checked.
        let (errors, _) = codes(
            "::test ns\nneed-int fn (a: Int): Int { a }\na ::hot::type/Str(1, need-int(\"x\"))\n",
        );
        assert!(errors.contains(&"type-mismatch"), "{errors:?}");
    }

    // S-C7: a function read off a value is that value, not a function the
    // root's name also names.
    #[test]
    fn test_call_through_a_field_calls_the_field() {
        let (errors, _) = codes(
            r#"
            ::test ns
            abs {f: (s) { concat(s, "!") }}
            r abs.f("x")
            h fn (): Str { abs.f("x", "y") }
            "#,
        );
        assert!(errors.is_empty(), "{errors:?}");
    }

    // S-C9: calls under a spread or `do` are checked.
    #[test]
    fn test_spread_and_do_operands_are_checked() {
        for value in [
            r#"[1, ...need-int("d")]"#,
            r#"if(true, do need-int("d"), 2)"#,
        ] {
            let source = format!("::test ns\nneed-int fn (a: Int): Int {{ a }}\nw {value}\n");
            let (errors, _) = codes(&source);
            assert_eq!(errors, vec!["type-mismatch"], "{value}");
        }
    }

    // S-C12: a fn bound in a top-level block shadows the function of the
    // same name, in the checker as at runtime.
    #[test]
    fn test_top_level_block_local_shadows_a_function() {
        let (errors, _) = codes(
            r#"
            ::test ns
            inc fn (x: Int): Int { add(x, 1) }
            r do {
                inc (s: Str): Str { concat(s, "!") }
                inc("a")
            }
            "#,
        );
        assert!(errors.is_empty(), "{errors:?}");
    }

    // S-D1: a standalone match is the union of its arms.
    #[test]
    fn test_standalone_match_type_is_the_union_of_its_arms() {
        let (errors, _) = codes(
            r#"
            ::test ns
            Dir enum { Up, Down }
            d Dir.Up
            r match d {
                Dir.Up => { 1 }
                Dir.Down => { "s" }
            }
            n uppercase(r)
            "#,
        );
        assert_eq!(errors, vec!["type-mismatch"]);
    }

    // S-D4: a nullable enum subject needs an arm for null.
    #[test]
    fn test_nullable_enum_match_needs_a_null_arm() {
        let source = r#"
            ::test ns
            Dir enum { Up, Down }
            f fn match (d: Dir?): Str {
                Dir.Up => { "up" }
                Dir.Down => { "down" }
            }
        "#;
        let errors = errors_of(source);
        let message = errors
            .iter()
            .find(|e| e.code() == "non-exhaustive-match")
            .map(|e| e.to_string())
            .unwrap_or_default();
        assert!(message.contains("`null`"), "{errors:?}");

        let (errors, _) = codes(&source.replace(
            "Dir.Down => { \"down\" }",
            "Dir.Down => { \"down\" }\n null => { \"none\" }",
        ));
        assert!(errors.is_empty(), "{errors:?}");
    }

    // S-D5: a lone `Result.Ok` arm swallows errors: a warning, not an error.
    #[test]
    fn test_ok_only_match_warns_that_err_is_swallowed() {
        let (errors, warnings) = codes(
            r#"
            ::test ns
            f fn match (r: Result): Str {
                Result.Ok => { "ok" }
            }
            "#,
        );
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(count(&warnings, "unhandled-err"), 1, "{warnings:?}");

        let (_, warnings) = codes(
            r#"
            ::test ns
            f fn match (r: Result): Str {
                Result.Ok => { "ok" }
                Result.Err => { "err" }
            }
            "#,
        );
        assert_eq!(count(&warnings, "unhandled-err"), 0, "{warnings:?}");
    }

    // S-D7: a type arm naming an open enum takes every variant.
    #[test]
    fn test_open_enum_type_arm_covers_every_variant() {
        let (errors, _) = codes(
            r#"
            ::test ns
            Animal enum open { Dog }
            f fn match (a: Animal): Str {
                Animal.Dog => { "dog" }
                Animal => { "some animal" }
            }
            "#,
        );
        assert!(errors.is_empty(), "{errors:?}");
    }

    // S-D8: a `Result.Err` arm is not reported missing.
    #[test]
    fn test_result_err_arm_is_not_reported_missing() {
        let errors = errors_of(
            r#"
            ::test ns
            f fn match (r: Result): Str {
                Result.Err => { "err" }
                Int => { "int" }
            }
            "#,
        );
        for error in &errors {
            assert!(!error.to_string().contains("Result.Err"), "{error}");
        }
    }

    // S-E1: `Fn<A, B>` takes functions.
    #[test]
    fn test_generic_fn_annotation_takes_functions() {
        let (errors, _) = codes(
            r#"
            ::test ns
            ap fn (g: Fn<Int, Int>, x: Int): Int { g(x) }
            inc fn (n: Int): Int { add(n, 1) }
            lf fn (a: Str): Str { a }, (a: Int): Int { a }
            a ap((n) { add(n, 1) }, 1)
            b ap(inc, 1)
            c ap(lf, 1)
            d ap(5, 1)
            "#,
        );
        assert_eq!(errors, vec!["type-mismatch"]);
    }

    // S-E2, S-E9: an arrow's parameter, declared return and body are
    // checked against its source and target, for every arity, and its
    // parameter doesn't leak out.
    #[test]
    fn test_arrow_implementations_are_checked() {
        for arrow in [
            "Code -> Str fn (c: Other): Str { \"ok\" }",
            "Code -> Int fn (c: Code): Any { \"notint\" }",
            "Str -> Code fn (s: Str): Code { s }",
            "Code -> Str fn (c: Code): Str { \"ok\" }, (c: Code, x: Int): Str { 5 }",
        ] {
            let source =
                format!("::test ns\nCode type {{ code: Int }}\nOther type {{ o: Int }}\n{arrow}\n");
            let (errors, _) = codes(&source);
            assert!(
                errors.contains(&"invalid-implementation"),
                "{arrow}: {errors:?}"
            );
        }
        let (errors, _) = codes(
            r#"
            ::test ns
            Code type { code: Int }
            n "hello"
            Int -> Code fn (n: Int): Code { Code({code: n}) }
            need fn (s: Str): Str { s }
            r need(n)
            "#,
        );
        assert!(errors.is_empty(), "{errors:?}");
    }

    // S-E3: a literal checked against a union with a literal member.
    #[test]
    fn test_literal_against_a_union_with_literal_members() {
        for (annotation, ok) in [
            (r#""low" | "high" | Null"#, false),
            (r#""low" | "high" | Int"#, false),
            (r#""low" | "medium""#, true),
            (r#""low" | Str"#, true),
        ] {
            let source =
                format!("::test ns\ng fn (s: {annotation}): Str {{ \"x\" }}\nr g(\"medium\")\n");
            let (errors, _) = codes(&source);
            assert_eq!(errors.is_empty(), ok, "{annotation}: {errors:?}");
        }
    }

    // S-E4, S-E5: `T?` takes a nullable union, and a record may leave out
    // an optional field.
    #[test]
    fn test_optional_union_and_optional_field() {
        let (errors, _) = codes(
            r#"
            ::test ns
            f fn (s: Str?): Str { "ok" }
            u if(true, "a")
            r f(u)
            M type "a" | null
            m: M "a"
            r2 f(m)
            T type { a: Int, b: Str? }
            g fn (t: T): Int { t.a }
            r3 g({a: 1})
            "#,
        );
        assert!(errors.is_empty(), "{errors:?}");
    }

    // S-E6: a one-letter type name is a type, not a generic parameter.
    #[test]
    fn test_one_letter_type_names_resolve() {
        let (errors, _) = codes(
            r#"
            ::test ns
            A type { n: Int }
            B type { a: A }
            B type fn (a: A): B { {a: a} }
            "#,
        );
        assert!(errors.is_empty(), "{errors:?}");
    }

    // S-E7: unresolved types are reported in bodies, and composite
    // literals count as literal arguments there.
    #[test]
    fn test_body_annotations_and_composite_literals() {
        let (errors, _) = codes(
            r#"
            ::test ns
            f fn (a: Int): Str {
                inner fn (x: Intt): Int { 1 }
                b: Strr 1
                "f"
            }
            "#,
        );
        assert_eq!(count(&errors, "unresolved-type"), 2, "{errors:?}");

        let (errors, _) = codes(
            r#"
            ::test ns
            need-int fn (i: Int): Int { i }
            b1 fn (): Int { need-int({a: 1}) }
            b2 fn (): Int { need-int([1]) }
            "#,
        );
        assert_eq!(count(&errors, "type-mismatch"), 2, "{errors:?}");
    }

    // S-E8: generic annotations check their base and their arity.
    #[test]
    fn test_generic_annotations_check_base_and_arity() {
        for (annotation, code) in [
            ("Option<Int>", "unresolved-type"),
            ("Vecc<Str>", "unresolved-type"),
            ("Result<Strr>", "unresolved-type"),
            ("Map<Str>", "invalid-generic-arity"),
            ("Map<Str, Int, Int>", "invalid-generic-arity"),
        ] {
            let source = format!("::test ns\np fn (a: {annotation}): Str {{ \"p\" }}\n");
            let (errors, _) = codes(&source);
            assert!(errors.contains(&code), "{annotation}: {errors:?}");
        }
    }

    // S-A5: a closed enum takes its payload type only through an arrow.
    #[test]
    fn test_closed_enum_takes_payload_only_through_an_arrow() {
        let (errors, _) = codes(
            r#"
            ::test ns
            Shape enum { Circle(Int) }
            area fn (s: Shape): Int { match s { Shape.Circle(r) => r } }
            r area(5)
            r2 area(Shape.Circle(7))
            "#,
        );
        assert_eq!(errors, vec!["type-mismatch"]);
    }

    // S-A6: a struct is not a Vec or a function; a type name is its
    // constructor, which is a function.
    #[test]
    fn test_named_types_against_vec_and_fn() {
        for call in ["cnt(d)", "apply(d, 1)", "takes-draft([])"] {
            let source = format!(
                r#"
                ::test ns
                Draft type {{ id: Int }}
                d Draft({{id: 1}})
                cnt fn (v: Vec): Int {{ length(v) }}
                apply fn (g: Fn, x: Int): Any {{ g(x) }}
                takes-draft fn (x: Draft): Int {{ 1 }}
                r {call}
                "#
            );
            let (errors, _) = codes(&source);
            assert_eq!(errors, vec!["type-mismatch"], "{call}");
        }
        let (errors, _) = codes(
            r#"
            ::test ns
            Draft type { id: Int }
            apply fn (g: Fn, x: Any): Any { g(x) }
            r apply(Draft, {id: 1})
            s map-vals({a: 1}, Str)
            "#,
        );
        assert!(errors.is_empty(), "{errors:?}");
    }

    // S-F1: a Vec literal's element type is the union of its elements, so
    // a Vec of another type's elements is caught. An index reads an element
    // of unknown type: `v[1]` is the Str here, and a union would refuse it.
    #[test]
    fn test_vec_literal_element_type_is_a_union() {
        let (errors, warnings) = codes(
            r#"
            ::test ns
            takes-str fn (s: Str): Str { s }
            v [1, "a"]
            r takes-str(v[1])
            f: Vec<Int> ["a", "b"]
            "#,
        );
        assert!(errors.is_empty(), "{errors:?}");
        assert!(warnings.contains(&"annotation-mismatch"), "{warnings:?}");
    }

    // S-F2: top-level deep sets update the root's type.
    #[test]
    fn test_top_level_deep_set_updates_the_root_type() {
        let (errors, warnings) = codes(
            r#"
            ::test ns
            cfg {port: "unset"}
            cfg.port 8080
            cfg.host "localhost"
            a add(cfg.port, 1)
            b concat(cfg.host, ":x")
            m {a: 1}
            m.a "str"
            c add(m.a, 1)
            "#,
        );
        assert_eq!(errors, vec!["type-mismatch"]);
        assert!(!warnings.contains(&"unknown-field"), "{warnings:?}");
    }

    // S-F3: a rebinding to a value of unknown type doesn't keep the
    // earlier type for other namespaces.
    #[test]
    fn test_rebinding_drops_the_earlier_type() {
        let errors = compile_files_and_get_errors(&[
            (
                "a.hot",
                "::demo::a ns\nread fn () { \"s\" }\nx 5\nx read()\n",
            ),
            ("b.hot", "::demo::b ns\nr concat(::demo::a/x, \"!\")\n"),
        ]);
        assert!(errors.is_empty(), "{errors:?}");
    }

    // S-F4: a top-level read of a later binding is an error; functions and
    // types are bound before anything runs.
    #[test]
    fn test_top_level_use_before_definition() {
        let (errors, _) = codes("::test ns\ny add(x, 1)\nx 5\n");
        assert_eq!(errors, vec!["use-before-definition"]);

        let (errors, _) = codes(
            r#"
            ::test ns
            y f(1)
            f fn (a: Int): Int { add(a, x) }
            x 5
            T2 type { a: Int }
            z T2({a: 1})
            "#,
        );
        assert!(errors.is_empty(), "{errors:?}");
    }

    // S-F5: a variant whose payload is `T?` reads through to `T`.
    #[test]
    fn test_optional_record_payload_reads_through() {
        let (errors, _) = codes(
            r#"
            ::test ns
            Shipped type { id: Str, receipt: Str }
            E enum { A(Shipped?), B }
            show fn (s: Shipped): Str { s.receipt }
            v E.A({id: "x", receipt: "r"})
            out match v {
                E.A => { show(v) }
                E.B => { "b" }
            }
            "#,
        );
        assert!(errors.is_empty(), "{errors:?}");
    }

    // S-F6: a scalar member of a union doesn't hide an unknown field.
    #[test]
    fn test_unknown_field_on_a_union_with_scalar_members() {
        let (_, warnings) = codes(
            r#"
            ::test ns
            Draft type { id: Str }
            b fn (x: Draft | Null): Any { x.nope }
            d fn (x: Draft | Str): Any { x.nope }
            "#,
        );
        assert_eq!(count(&warnings, "unknown-field"), 2, "{warnings:?}");
    }

    // S-B5: a path read through a qualified name is checked.
    #[test]
    fn test_qualified_path_reads_are_checked() {
        let (_, warnings) = compile_files(&[
            ("a.hot", "::demo::a ns\ncfg {port: 8080}\n"),
            ("b.hot", "::demo::b ns\n::a ::demo::a\nr ::a/cfg.nope\n"),
        ]);
        let warnings: Vec<_> = warnings.iter().map(CompilerError::code).collect();
        assert!(warnings.contains(&"unknown-field"), "{warnings:?}");
    }

    // Cosmetic: one unresolved-type per parameter; the arity error names
    // the nearest arity; a nested function's mismatch names it.
    #[test]
    fn test_diagnostic_details() {
        let (errors, _) = codes("::test ns\np fn (a: Strr): Str { \"p\" }\n");
        assert_eq!(errors, vec!["unresolved-type"]);

        let errors = errors_of(
            "::test ns\nf fn (a: Int): Int { a }, (a: Int, b: Int, c: Int, d: Int): Int { a }\nr f(1, 2, 3, 4, 5)\n",
        );
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, CompilerError::ArityMismatch { expected: 4, .. })),
            "{errors:?}"
        );

        let warnings = compile_and_get_warnings(
            "::test ns\nouter fn (xs: Vec<Int>): Int {\n  g fn (x: Int): Int { \"nope\" }\n  1\n}\n",
        );
        assert!(
            warnings.iter().any(|w| matches!(
                w,
                CompilerError::AnnotationMismatch { name, .. } if name == "g"
            )),
            "{warnings:?}"
        );

        let errors = errors_of("::test ns\nFruit type open \"a\" | \"b\"\nFruit type \"c\"\n");
        let mismatches: Vec<_> = errors
            .iter()
            .filter(|e| matches!(e, CompilerError::OpenLiteralUnionMismatch { .. }))
            .collect();
        assert_eq!(mismatches.len(), 1, "{errors:?}");
        assert!(mismatches[0].location().is_some(), "{errors:?}");
    }

    /// The `actual` type of each argument mismatch.
    fn mismatch_actuals(errors: &[CompilerError]) -> Vec<String> {
        errors
            .iter()
            .filter_map(|e| match e {
                CompilerError::TypeMismatch { actual, .. } => Some(actual.clone()),
                _ => None,
            })
            .collect()
    }

    // S-D1 with static-a's variant and union subjects: a match whose arms
    // take every value of a variant-typed or union-typed subject never
    // yields null.
    #[test]
    fn test_exhaustive_match_on_variant_or_union_subject_is_not_nullable() {
        let errors = errors_of(
            "::test ns\nDir enum { Up, Down }\nd Dir.Up\nr match d {\n  Dir.Up => { 1 }\n  Dir.Down => { \"s\" }\n}\nn uppercase(r)\n",
        );
        assert_eq!(mismatch_actuals(&errors), vec!["Int | Str"], "{errors:?}");

        let errors = errors_of(
            "::test ns\nDraft type { id: Int }\nPaid type { id: Int }\nOrder type Draft | Paid\npick fn (): Order { Draft({id: 1}) }\no pick()\nr match o { Draft => { 1 } Paid => { \"p\" } }\nn uppercase(r)\n",
        );
        assert_eq!(mismatch_actuals(&errors), vec!["Int | Str"], "{errors:?}");
    }

    // S-E5 with static-a's nominal constructor results: a declared field
    // the constructor's Map leaves out is still a known field.
    #[test]
    fn test_constructed_value_knows_fields_its_map_leaves_out() {
        let warnings = compile_and_get_warnings(
            "::test ns\nDraft type { id: Str, note: Str? }\ne Draft({id: \"x\"})\nf e.note\ng e.nope\n",
        );
        let unknown: Vec<String> = warnings
            .iter()
            .filter(|w| w.code() == "unknown-field")
            .map(|w| format!("{w:?}"))
            .collect();
        assert_eq!(unknown.len(), 1, "{warnings:?}");
        assert!(unknown[0].contains("nope"), "{warnings:?}");
    }

    // A payload variant named bare is its constructor, so it passes for
    // `Fn` like a type's constructor does.
    #[test]
    fn test_payload_variant_reference_is_a_function() {
        let errors =
            compile_and_get_type_errors("::test ns\nE enum { V(Int), U }\nr call(E.V, [1])\n");
        assert!(errors.is_empty(), "{errors:?}");
    }
}

#[cfg(test)]
mod body_mismatch_residuals {
    use super::*;

    /// The messages of the type mismatches `source` gives.
    fn mismatches(source: &str) -> Vec<String> {
        compile_and_get_type_errors(source)
            .iter()
            .filter_map(|e| match e {
                CompilerError::TypeMismatch { message, .. } => Some(message.clone()),
                _ => None,
            })
            .collect()
    }

    fn warning_codes(source: &str) -> Vec<&'static str> {
        compile_and_get_warnings(source)
            .iter()
            .map(CompilerError::code)
            .collect()
    }

    const ORDERS: &str = "::test ns
Draft type { id: Int, total: Int }
Paid type { id: Int, total: Int, receipt: Str }
ship fn (order: Paid, t: Str): Str { t }
";

    // S-A1 in a body: a constructed record is its type there as well, by
    // a local binding, inline, piped, and as a parameter.
    #[test]
    fn test_constructed_record_mismatch_in_body() {
        for body in [
            "go fn (): Str {\n    d Draft({id: 1, total: 0})\n    ship(d, \"x\")\n}\n",
            "go fn (): Str { ship(Draft({id: 2, total: 0}), \"y\") }\n",
            "go fn (): Str { d Draft({id: 1, total: 0})  d |> ship(\"x\") }\n",
            "go fn (p: Draft): Str { ship(p, \"x\") }\n",
            "go fn (): Any { f (x: Int): Str { ship(Draft({id: 2, total: 0}), \"y\") }  f }\n",
        ] {
            let found = mismatches(&format!("{ORDERS}{body}"));
            assert_eq!(found.len(), 1, "{body}: {found:?}");
            assert!(
                found[0].contains("Paid") && found[0].contains("Draft"),
                "{found:?}"
            );
        }
    }

    // The state-machine example: no `apply` overload takes a Draft with a
    // Ship action, in a body as at the top level.
    #[test]
    fn test_overloaded_transition_mismatch_in_body() {
        let source = "::test ns
Draft type { id: Int, total: Int }
Paid type { id: Int, total: Int, receipt: Str }
Shipped type { id: Int, receipt: Str, tracking: Str }
AddItem type fn (price: Int): AddItem { AddItem({price: price}) }
Pay type fn (receipt: Str): Pay { Pay({receipt: receipt}) }
Ship type fn (tracking: Str): Ship { Ship({tracking: tracking}) }
apply fn
(order: Draft, action: AddItem): Draft { order },
(order: Draft, action: Pay): Paid { Paid({id: order.id, total: order.total, receipt: action.receipt}) },
(order: Paid, action: Ship): Shipped { Shipped({id: order.id, receipt: order.receipt, tracking: action.tracking}) }
ok fn (): Shipped {
    Draft({id: 1, total: 0}) |> apply(AddItem(25)) |> apply(Pay(\"r\")) |> apply(Ship(\"1Z\"))
}
bad fn (): Shipped { Draft({id: 1, total: 0}) |> apply(Ship(\"1Z\")) }
bad2 fn (): Shipped { d Draft({id: 1, total: 0})  apply(d, Ship(\"1Z\")) }
";
        let found = mismatches(source);
        assert_eq!(found.len(), 2, "{found:?}");
        assert!(
            found
                .iter()
                .all(|m| m.starts_with("No overload of 'apply'")),
            "{found:?}"
        );
    }

    const ORDER_MACHINE: &str = "::test ns
Draft type { id: Int, total: Int }
Paid type { id: Int, total: Int, receipt: Str }
Shipped type { id: Int, receipt: Str, tracking: Str }
Order type Draft | Paid | Shipped
add-item fn (order: Draft, price: Int): Draft { Draft({id: order.id, total: add(order.total, price)}) }
pay fn (order: Draft, receipt: Str): Paid { Paid({id: order.id, total: order.total, receipt}) }
AddItem type fn (price: Int): AddItem { AddItem({price: price}) }
Pay type fn (receipt: Str): Pay { Pay({receipt: receipt}) }
Ship type fn (tracking: Str): Ship { Ship({tracking: tracking}) }
apply fn
(order: Draft, action: AddItem): Draft { add-item(order, action.price) },
(order: Draft, action: Pay): Paid { pay(order, action.receipt) },
(order: Paid, action: Ship): Shipped { Shipped({id: order.id, receipt: order.receipt, tracking: action.tracking}) }
untyped fn (x: Any): Any { x }
";

    // A call whose arguments choose one overload has that overload's
    // declared type, so a later call, pipe stage or annotation is checked
    // against it: the Draft `apply(d, AddItem)` returns takes no Ship.
    #[test]
    fn test_chosen_overload_result_is_its_declared_type() {
        for tail in [
            "d apply(Draft({id: 1, total: 0}), AddItem(25))\nx apply(d, Ship(\"1\"))\n",
            "x Draft({id: 1, total: 0}) |> apply(AddItem(25)) |> apply(Ship(\"1\"))\n",
            "x apply(apply(Draft({id: 1, total: 0}), AddItem(25)), Ship(\"1\"))\n",
            "shipped: Shipped Draft({id: 1, total: 0}) |> apply(AddItem(25)) |> apply(Ship(\"1\"))\n",
            "f fn (d: Draft): Shipped {\n  p apply(d, AddItem(1))\n  apply(p, Ship(\"x\"))\n}\n",
            "f fn (d: Draft): Shipped { d |> apply(AddItem(1)) |> apply(Ship(\"x\")) }\n",
        ] {
            let found = mismatches(&format!("{ORDER_MACHINE}{tail}"));
            assert_eq!(found.len(), 1, "{tail}: {found:?}");
            assert!(
                found[0].starts_with("No overload of 'apply' accepts (::test/Draft, ::test/Ship)"),
                "{tail}: {found:?}"
            );
        }
        let source = format!(
            "{ORDER_MACHINE}shipped: Shipped\n    Draft({{id: 1, total: 0}})\n    |> apply(AddItem(25))\n    |> apply(Pay(\"r\"))\n    |> apply(Ship(\"1Z\"))\n"
        );
        assert!(mismatches(&source).is_empty(), "{:?}", mismatches(&source));
        let warnings = warning_codes(&source);
        assert!(!warnings.contains(&"annotation-mismatch"), "{warnings:?}");
        let warnings = warning_codes(&format!(
            "{ORDER_MACHINE}x: Shipped Draft({{id: 1, total: 0}}) |> apply(AddItem(25)) |> apply(Pay(\"r\"))\n"
        ));
        assert!(warnings.contains(&"annotation-mismatch"), "{warnings:?}");
    }

    // A plain function's declared record type is its call's type, nested and
    // piped as when bound, in a body as at the top level.
    #[test]
    fn test_declared_record_return_is_definite() {
        for tail in [
            "d Draft({id: 1, total: 0})\np pay(d, \"r\")\nx add-item(p, 1)\n",
            "x add-item(pay(Draft({id: 1, total: 0}), \"r\"), 1)\n",
            "x Draft({id: 1, total: 0}) |> pay(\"r\") |> add-item(1)\n",
            "f fn (d: Draft): Draft { add-item(pay(d, \"r\"), 1) }\n",
            "f fn (d: Draft): Draft {\n  p pay(d, \"r\")\n  add-item(p, 1)\n}\n",
        ] {
            let found = mismatches(&format!("{ORDER_MACHINE}{tail}"));
            assert_eq!(found.len(), 1, "{tail}: {found:?}");
            assert!(
                found[0].contains("expected ::test/Draft, got ::test/Paid"),
                "{tail}: {found:?}"
            );
        }
    }

    // Arguments that don't tell which overload runs leave the result
    // unknown: an `Any` argument, a union, and a union-typed result.
    #[test]
    fn test_imprecise_overload_result_stays_quiet() {
        for tail in [
            "d apply(untyped(1), AddItem(1))\nx add-item(d, 1)\n",
            "f fn (o: Draft | Paid): Int {\n  r apply(o, Pay(\"x\"))\n  add-item(r, 1)\n  1\n}\n",
            "k fn (o: Order): Order { o }\nx apply(k(Draft({id: 1, total: 0})), AddItem(1))\ny add-item(x, 1)\n",
        ] {
            let found = mismatches(&format!("{ORDER_MACHINE}{tail}"));
            assert!(found.is_empty(), "{tail}: {found:?}");
        }
    }

    // Values the body can't be sure of stay quiet: an enum value where one
    // of its variants is taken, a matched value read through its payload,
    // a type passed as its constructor, and a rest parameter's Vec.
    #[test]
    fn test_imprecise_body_values_stay_quiet() {
        let source = "::test ns
Item type { sku: Str }
Order enum { Draft(Item), Paid(Item) }
Action enum { AddItem(Item), Pay }
add-item fn (order: Order.Draft, action: Action.AddItem): Order { order }
step fn match (order: Order, action: Action): Order {
  Order.Draft => { add-item(order, action) }
  _ => { order }
}
Mount ::hot::box/BoxMount
build fn (): Map { map-vals({data: {resource: \"r\", dest: \"/data\"}}, Mount) }
sum fn (...nums: Int): Int { reduce(nums, (a, b) { add(a, b) }, 0) }
";
        assert_eq!(mismatches(source), Vec::<String>::new());
    }

    // fndefs/t-arrow-nonlit: an arrow's body has its own scope, and a
    // parameter declared `Str` passed where an `Int` is taken is reported.
    #[test]
    fn test_scalar_parameter_mismatch_in_arrow_and_body() {
        let source = "::test ns
Code type { code: Int }
need-int fn (i: Int): Int { i }
Str -> Code fn (s: Str): Code { Code({code: need-int(s)}) }
plain fn (s: Str): Code { Code({code: need-int(s)}) }
";
        let found = mismatches(source);
        assert_eq!(found.len(), 2, "{found:?}");
    }

    // A variant built inside a Map literal is that variant (infer/rt1).
    #[test]
    fn test_variant_in_map_literal_field() {
        let found = mismatches(
            "::test ns\nRec type { n: Int }\nE enum { A(Int), B }\nr Rec({n: E.A(5)})\n",
        );
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].contains("E.A"), "{found:?}");
    }

    // A spread Vec literal has a known length (calls/spread1).
    #[test]
    fn test_spread_literal_counts_its_items() {
        let errors = compile_and_get_type_errors(
            "::test ns\nf fn (a: Int, b: Int): Int { add(a, b) }\na f(...[1, 2, 3])\nb f(...[1, 2])\n",
        );
        let arity: Vec<_> = errors
            .iter()
            .filter(|e| matches!(e, CompilerError::ArityMismatch { .. }))
            .collect();
        assert_eq!(arity.len(), 1, "{errors:?}");
    }

    // A Dec literal never equals an Int member of a literal union
    // (calls/litcmp).
    #[test]
    fn test_dec_literal_compared_with_int_union() {
        let warnings =
            warning_codes("::test ns\nLevel type 1 | 2\nlv fn (x: Level): Bool { eq(x, 1.0) }\n");
        assert!(warnings.contains(&"impossible-comparison"), "{warnings:?}");
        let warnings =
            warning_codes("::test ns\nDL type 1.0 | 2.5\nlv fn (x: DL): Bool { eq(x, 1.0) }\n");
        assert!(!warnings.contains(&"impossible-comparison"), "{warnings:?}");
    }

    // A type a program declares takes no type parameters (t-gen-result).
    #[test]
    fn test_generic_parameters_on_a_user_type() {
        let errors = compile_and_get_type_errors(
            "::test ns\nE enum { A, B }\ng fn (e: E<Int>): Str { \"g\" }\nr g(E.A)\n",
        );
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, CompilerError::InvalidGenericArity { .. })),
            "{errors:?}"
        );
        assert!(
            !errors
                .iter()
                .any(|e| matches!(e, CompilerError::TypeMismatch { .. })),
            "{errors:?}"
        );
    }

    // An annotated plain Map carries no tag, so a record type's arm never
    // matches it (infer/t1).
    #[test]
    fn test_record_arm_on_plain_map() {
        let warnings = warning_codes(
            "::test ns\nDraft type { id: Str }\nx: Draft {id: \"x\"}\nr match x {\n    Draft => { 1 }\n    _ => { 2 }\n}\n",
        );
        assert!(warnings.contains(&"arm-never-matches"), "{warnings:?}");
        let warnings = warning_codes(
            "::test ns\nDraft type { id: Str }\nx Draft({id: \"x\"})\nr match x {\n    Draft => { 1 }\n}\n",
        );
        assert!(!warnings.contains(&"arm-never-matches"), "{warnings:?}");
    }

    // An unknown field of a constructed record names its type.
    #[test]
    fn test_unknown_field_names_the_record_type() {
        let warnings =
            compile_and_get_warnings("::test ns\nP type { a: Int }\np P({a: 1})\nq p.zz\n");
        let shown: Vec<String> = warnings
            .iter()
            .filter(|w| w.code() == "unknown-field")
            .map(|w| format!("{w:?}"))
            .collect();
        assert_eq!(shown.len(), 1, "{warnings:?}");
        assert!(!shown[0].contains("<record>"), "{shown:?}");
    }

    // R-B7: a local type named as a constrained namespace type is a type of
    // its own, so that type's constraint doesn't apply to it and nothing is
    // reported.
    #[test]
    fn test_local_type_shadowing_constrained_type() {
        let errors = compile_and_get_type_errors(
            "::test ns\nPos type Int where gt(%, 0)\nmain fn () {\n  Pos type { name: Str }\n  Pos({name: \"a\"})\n}\n",
        );
        assert!(
            !errors.iter().any(|e| e.code() == "unsupported-constraint"),
            "{errors:?}"
        );
        let errors = compile_and_get_type_errors(
            "::test ns\nPos type Int\nmain fn () {\n  Pos type { name: Str }\n  Pos({name: \"a\"})\n}\n",
        );
        assert!(
            !errors.iter().any(|e| e.code() == "unsupported-constraint"),
            "{errors:?}"
        );
    }
}

/// Regressions from the PR #409 review (static checker: overload choice,
/// match subjects, annotations, constructors and edge cases).
#[cfg(test)]
mod pr409_review_checker {
    use super::*;

    fn check(source: &str) -> (Vec<CompilerError>, Vec<CompilerError>) {
        compile_files(&[("test.hot", source)])
    }

    fn codes(errors: &[CompilerError]) -> Vec<&'static str> {
        errors.iter().map(CompilerError::code).collect()
    }

    fn ambiguous(warnings: &[CompilerError]) -> bool {
        warnings.iter().any(|w| w.code() == "ambiguous-overload")
    }

    /// H12: an overload declaring a variant's own type beats one declaring
    /// its enum, as the VM's tie-break does.
    #[test]
    fn variant_overload_beats_its_enum_without_ambiguity() {
        for order in [
            "f fn\n  (a: Action): Str { \"enum\" },\n  (a: Action.AddItem): Str { \"variant\" }\n",
            "f fn\n  (a: Action.AddItem): Str { \"variant\" },\n  (a: Action): Str { \"enum\" }\n",
        ] {
            let source = format!(
                "::test ns\nAction enum {{ AddItem(Str), Clear }}\n{order}r: Str f(Action.AddItem(\"x\"))\n"
            );
            let (errors, warnings) = check(&source);
            assert!(errors.is_empty(), "{order}: {errors:?}");
            assert!(!ambiguous(&warnings), "{order}: {warnings:?}");
        }
    }

    /// H14: a `Fn` parameter declares a function argument's own type, ahead
    /// of a union naming `Fn`.
    #[test]
    fn fn_parameter_beats_a_union_naming_fn() {
        let source = "::test ns
f fn
  (cb: Fn): Str { \"fn\" },
  (x: Fn | Str): Str { \"fn-or-str\" }
r f((x) { x })
";
        let (errors, warnings) = check(source);
        assert!(errors.is_empty(), "{errors:?}");
        assert!(!ambiguous(&warnings), "{warnings:?}");
    }

    /// H15: a literal argument fits only the literal unions that list it,
    /// written or piped.
    #[test]
    fn literal_argument_fits_only_unions_listing_it() {
        let source = "::test ns
A type \"a\" | \"b\"
B type \"c\" | \"d\"
handle fn
  (x: A): Str { \"A\" },
  (x: B): Str { \"B\" }
r handle(\"c\")
s \"a\" |> handle()
";
        let (errors, warnings) = check(source);
        assert!(errors.is_empty(), "{errors:?}");
        assert!(!ambiguous(&warnings), "{warnings:?}");

        let source = "::test ns
Fruit type \"apple\" | \"pear\"
f fn (x: Fruit): Str { x }
r \"plum\" |> f()
";
        // As the call `f("plum")` is.
        let (errors, _) = check(source);
        assert_eq!(codes(&errors), vec!["constraint-violation"], "{errors:?}");
    }

    /// H17: a top-level `Enum.Variant` annotation keeps the variant type
    /// where another namespace reads the value.
    #[test]
    fn top_level_variant_annotation_is_the_variant() {
        let (errors, _) = compile_files(&[
            (
                "a.hot",
                "::test::a ns\nDir enum { Up, Down }\nx: Dir.Up Dir.Up\nneed-down fn (d: Dir.Down): Str { \"down\" }\n",
            ),
            (
                "b.hot",
                "::test::b ns\nr ::test::a/need-down(::test::a/x)\n",
            ),
        ]);
        assert_eq!(codes(&errors), vec!["type-mismatch"], "{errors:?}");
    }

    /// H18: a function named after a type over a built-in one is a
    /// constructor, so the literal it takes isn't reported.
    #[test]
    fn standalone_constructor_takes_its_literal() {
        let source = "::test ns
Meters type Int
Meters fn (s: Str): Meters { Meters(length(s)) }
m Meters(\"abc\")
";
        let (errors, _) = check(source);
        assert!(errors.is_empty(), "{errors:?}");
    }

    /// A value of an enum isn't a function; a payload variant's
    /// constructor is.
    #[test]
    fn enum_value_is_not_a_function() {
        let source = "::test ns
Dir enum { Up, Down }
takes-fn fn (cb: Fn): Str { \"fn\" }
d: Dir Dir.Up
a takes-fn(d)
";
        let (errors, _) = check(source);
        assert_eq!(codes(&errors), vec!["type-mismatch"], "{errors:?}");
    }

    /// A var import of a type names it by the importing namespace's path.
    #[test]
    fn reexported_type_resolves_by_its_import_path() {
        let (errors, _) = compile_files(&[
            ("a.hot", "::test::a ns\nPoint type { x: Int }\n"),
            ("b.hot", "::test::b ns\nPoint ::test::a/Point\n"),
            (
                "c.hot",
                "::test::c ns\nf fn (p: ::test::b/Point): Int { p.x }\nr f(::test::a/Point({x: 3}))\n",
            ),
        ]);
        assert!(errors.is_empty(), "{errors:?}");
    }

    /// An arrow can't add a variant to a closed enum, whichever namespace
    /// is registered first.
    #[test]
    fn closed_enum_arrow_is_reported_in_any_namespace_order() {
        let (errors, _) = compile_files(&[
            (
                "a.hot",
                "::test::a ns\nBird type { name: Str }\nBird -> ::test::z/Animal.Bird\n",
            ),
            ("z.hot", "::test::z ns\nAnimal enum { Dog, Cat }\n"),
        ]);
        assert!(
            errors
                .iter()
                .any(|e| e.code() == "unresolved-type" && e.to_string().contains("closed enum")),
            "{errors:?}"
        );
    }

    /// `Order?` matches need an arm for each member and for null.
    #[test]
    fn nullable_union_and_variant_matches_need_null() {
        let source = "::test ns
Draft type { id: Int }
Paid type { id: Int, receipt: Str }
Order type Draft | Paid
Action enum { AddItem(Int), Clear }
opt-union fn (o: Order?): Str {
  match o {
    Draft => { \"draft\" }
    Paid => { \"paid\" }
  }
}
opt-variant fn (a: Action.AddItem?): Str {
  match a {
    Action.AddItem => { \"add\" }
  }
}
";
        let (errors, _) = check(source);
        let missing: Vec<&Vec<String>> = errors
            .iter()
            .filter_map(|e| match e {
                CompilerError::NonExhaustiveMatch {
                    missing_variants, ..
                } => Some(missing_variants),
                _ => None,
            })
            .collect();
        assert_eq!(
            missing,
            vec![&vec!["Null".to_string()], &vec!["null".to_string()]],
            "{errors:?}"
        );
    }

    /// `Map(record)` converts a record declared in another namespace.
    #[test]
    fn map_of_a_record_from_another_namespace() {
        let (errors, _) = compile_files(&[
            ("a.hot", "::test::a ns\nRec type { x: Int }\n"),
            ("b.hot", "::test::b ns\nm Map(::test::a/Rec({x: 1}))\n"),
        ]);
        assert!(errors.is_empty(), "{errors:?}");
    }

    /// `Fn<A, R>` in a type alias or a record field is a function type,
    /// which a `Fn` or `Fn<A, R>` parameter takes.
    #[test]
    fn fn_generic_in_alias_and_field_is_a_function() {
        let source = "::test ns
Handler type { run: Fn<Int, Str> }
Mapper type Fn<Int, Str>
takes-fn fn (cb: Fn): Str { \"fn\" }
takes-typed fn (cb: Fn<Int, Str>): Str { \"typed\" }
h Handler({run: (x) { \"a\" }})
m: Mapper (x) { \"b\" }
a takes-fn(h.run)
b takes-typed(h.run)
c takes-fn(m)
d takes-typed(m)
";
        let (errors, warnings) = check(source);
        assert!(errors.is_empty(), "{errors:?}");
        assert!(
            !warnings.iter().any(|w| w.code() == "annotation-mismatch"),
            "{warnings:?}"
        );
    }

    /// H16: a name a record-payload variant's arm matched still holds the
    /// variant: it is its enum and its variant at a parameter, in a pipe
    /// as in a call, at the top level as in a body, and a parameter of one
    /// signature declaring the payload's type takes it too, as the VM's
    /// parameter check reads it through.
    #[test]
    fn matched_record_payload_variant_keeps_its_type() {
        let source = "::test ns
Draft type { id: Int }
Order enum { Draft(Draft), Placed(Draft) }
takes-order fn (o: Order): Str { \"order\" }
takes-draft fn (d: Draft): Str { \"draft\" }
takes-variant fn (d: Order.Draft): Str { \"variant\" }
ov fn
  (o: Order): Str { \"ov-order\" },
  (d: Draft): Str { \"ov-draft\" }
order Order.Draft(Draft({id: 1}))
a match order {
  Order.Draft => { takes-order(order) }
  _ => { \"other\" }
}
b match order {
  Order.Draft => { order |> takes-order() }
  _ => { \"other\" }
}
c match order {
  Order.Draft => { takes-draft(order) }
  _ => { \"other\" }
}
d match order {
  Order.Draft => { takes-variant(order) }
  _ => { \"other\" }
}
e: Int match order {
  Order.Draft => { order.id }
  _ => { 0 }
}
f match order {
  Order.Draft => { ov(order) }
  _ => { \"other\" }
}
g takes-draft(order)
in-body fn (o: Order): Str {
  match o {
    Order.Draft => { o |> takes-order() }
    _ => { \"other\" }
  }
}
";
        let (errors, warnings) = check(source);
        assert!(errors.is_empty(), "{errors:?}");
        assert!(!ambiguous(&warnings), "{warnings:?}");
    }

    /// H16: overload dispatch goes by the variant's tag, so overloads that
    /// declare only payload-like records take no variant.
    #[test]
    fn overloads_of_payload_records_take_no_variant() {
        let source = "::test ns
Draft type { id: Int }
Paid type { id: Int, r: Str }
Order enum { Draft(Draft), Placed(Draft) }
ov fn
  (d: Draft): Str { \"ov-draft\" },
  (p: Paid): Str { \"ov-paid\" }
r ov(Order.Draft(Draft({id: 1})))
";
        let (errors, _) = check(source);
        assert_eq!(codes(&errors), vec!["type-mismatch"], "{errors:?}");
    }

    /// A variant that holds a record reads as it where the record is
    /// declared: a field builds the record from it, in both constructor
    /// forms and through `?` and `Vec`, and an annotation takes it. Another
    /// record's field or annotation doesn't, and neither does a variant that
    /// holds something else.
    #[test]
    fn record_payload_variant_fits_where_its_record_is_declared() {
        let source = "::test ns
Draft type { id: Int }
Paid type { id: Int }
Order enum { Draft(Draft), Note(Str) }
Holder type { d: Draft }
Opt type { d: Draft? }
Many type { ds: Vec<Draft> }
order Order.Draft(Draft({id: 1}))
a Holder(d: Order.Draft(Draft({id: 1})))
b Holder({d: Order.Draft(Draft({id: 1}))})
c Opt(d: Order.Draft(Draft({id: 1})))
e Many(ds: [Order.Draft(Draft({id: 1}))])
f Draft(Order.Draft(Draft({id: 1})))
in-body fn (): Int {
  g: Draft Order.Draft(Draft({id: 1}))
  g.id
}
";
        let (errors, warnings) = check(source);
        assert!(errors.is_empty(), "{errors:?}");
        assert!(warnings.is_empty(), "{warnings:?}");

        let source = "::test ns
Draft type { id: Int }
Paid type { id: Int }
Order enum { Draft(Draft), Note(Str) }
Holder type { d: Draft }
PaidHolder type { p: Paid }
a PaidHolder(p: Order.Draft(Draft({id: 1})))
b Holder(d: Order.Note(\"n\"))
in-body fn (): Int {
  c: Paid Order.Draft(Draft({id: 1}))
  c.id
}
";
        let (errors, warnings) = check(source);
        assert_eq!(
            codes(&errors),
            vec!["type-mismatch", "type-mismatch"],
            "{errors:?}"
        );
        assert_eq!(
            codes(&warnings),
            vec!["annotation-mismatch"],
            "{warnings:?}"
        );
    }

    /// In a `Result.Err` arm the matched name holds what the Err carries,
    /// not the type the name had before the match. The other arms keep
    /// that type.
    #[test]
    fn result_err_arm_does_not_keep_the_subject_type() {
        let source = "::test ns
Item type { id: Str }
mk fn (id: Str?): Item {
  if(is-null(id), Result.Err(\"no id\"), Item({id: id}))
}
by-name fn (): Bool {
  item mk(null)
  match item {
    Result.Err => { contains(item, \"no id\") }
    _ => { false }
  }
}
by-binding fn (): Bool {
  item mk(null)
  match item {
    Result.Err (e) => { contains(e, \"no id\") }
    _ => { false }
  }
}
ok-arm fn (): Str {
  item mk(\"a\")
  match item {
    Result.Err => { \"err\" }
    Result.Ok => { item.id }
  }
}
";
        let (errors, warnings) = check(source);
        assert!(errors.is_empty(), "{errors:?}");
        assert!(warnings.is_empty(), "{warnings:?}");

        let source = "::test ns
Item type { id: Str }
mk fn (id: Str?): Item {
  if(is-null(id), Result.Err(\"no id\"), Item({id: id}))
}
default-arm fn (): Str {
  item mk(\"a\")
  match item {
    Result.Err => { \"err\" }
    _ => { item.nope }
  }
}
";
        let (errors, warnings) = check(source);
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(codes(&warnings), vec!["unknown-field"], "{warnings:?}");
    }

    /// An arm of a `cond`, `match` or `if` that is itself one has a union of
    /// its own. The flow's type is one flat union, so an annotation that
    /// names one of the inner alternatives is not reported: handing an Err
    /// back from two levels of `is-err` checks is the ordinary way to
    /// propagate it.
    #[test]
    fn nested_flow_arms_make_one_flat_union() {
        let source = "::test ns
Box type { n: Int }
mk fn (s: Str): Box { Box({n: length(s)}) }
name fn (i: Int): Str { Str(i) }
by-cond fn (i: Int): Int {
  a name(i)
  cond {
    is-err(a) => { a }
    => {
      b mk(a)
      cond {
        is-err(b) => { b }
        => { b.n }
      }
    }
  }
}
by-if fn (i: Int): Int {
  a name(i)
  cond {
    is-err(a) => { a }
    => {
      b mk(a)
      if(is-err(b), b, b.n)
    }
  }
}
by-match fn (i: Int): Int {
  a name(i)
  match a {
    Result.Err => { a }
    _ => {
      b mk(a)
      match b {
        Result.Err => { b }
        _ => { b.n }
      }
    }
  }
}
";
        let (errors, warnings) = check(source);
        assert!(errors.is_empty(), "{errors:?}");
        assert!(warnings.is_empty(), "{warnings:?}");

        // No alternative, at any depth, is the annotation: still reported.
        let source = "::test ns
Box type { n: Int }
mk fn (s: Str): Box { Box({n: length(s)}) }
name fn (i: Int): Str { Str(i) }
wrong fn (i: Int): Bool {
  a name(i)
  cond {
    is-err(a) => { a }
    => {
      b mk(a)
      cond {
        is-err(b) => { b }
        => { b.n }
      }
    }
  }
}
";
        let (errors, warnings) = check(source);
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(
            codes(&warnings),
            vec!["annotation-mismatch"],
            "{warnings:?}"
        );
    }

    /// A non-exhaustive `match` on a union of types says so. It used to
    /// carry the help for a literal union.
    #[test]
    fn union_of_types_match_is_reported_as_one() {
        use hot::lang::errors::MatchSubject;
        let source = "::test ns
Media enum open { Image(Str) }
Failure type { status: Int }
load fn (path: Str): Media | Failure { Failure({status: 404}) }
show fn (path: Str): Str {
  got load(path)
  match got {
    Media.Image => { \"image\" }
    Failure => { \"failure\" }
  }
}
";
        let (errors, _) = check(source);
        assert_eq!(codes(&errors), vec!["non-exhaustive-match"], "{errors:?}");
        assert!(
            matches!(
                &errors[0],
                CompilerError::NonExhaustiveMatch {
                    subject: MatchSubject::TypeUnion,
                    missing_variants,
                    ..
                } if missing_variants == &vec!["Media".to_string()]
            ),
            "{errors:?}"
        );
    }

    /// A lone `Result.Ok` arm takes no `Err`, so the match may be null,
    /// whatever its subject.
    #[test]
    fn lone_ok_arm_match_may_be_null() {
        let source = "::test ns
Dir enum { Up, Down }
d: Dir Dir.Up
x: Int match d { Result.Ok => { \"ok\" } }
";
        let (_, warnings) = check(source);
        let shown: Vec<String> = warnings
            .iter()
            .filter(|w| w.code() == "annotation-mismatch")
            .map(ToString::to_string)
            .collect();
        assert_eq!(shown.len(), 1, "{warnings:?}");
        assert!(shown[0].contains("Str?"), "{shown:?}");
    }

    /// `Enum.Variant.callback(x)` calls what the path reads, not the
    /// variant's constructor.
    #[test]
    fn call_through_a_variant_path_is_not_its_constructor() {
        let source = "::test ns
E enum { V(Int), U }
r: Int E.V.callback(1)
";
        let (_, warnings) = check(source);
        assert!(
            !warnings
                .iter()
                .any(|w| matches!(w.code(), "annotation-mismatch" | "variant-as-payload")),
            "{warnings:?}"
        );
    }

    /// A record field's type is certain unless its own type has
    /// constructors: a same-named function in another namespace isn't one.
    #[test]
    fn unrelated_same_named_function_leaves_a_field_certain() {
        let (errors, _) = compile_files(&[
            (
                "a.hot",
                "::test::a ns\nInner type { x: Int }\nOuter type { inner: Inner }\no Outer({inner: 5})\n",
            ),
            ("b.hot", "::test::b ns\nInner fn (s: Str): Str { s }\n"),
        ]);
        assert_eq!(codes(&errors), vec!["type-mismatch"], "{errors:?}");
    }
}

/// Round-3 review of PR #409: the checker's overload choice and match
/// typing agree with what the VM runs.
mod pr409_review3_checker {
    use super::*;

    fn check(source: &str) -> (Vec<CompilerError>, Vec<CompilerError>) {
        compile_files(&[("test.hot", source)])
    }

    fn codes(errors: &[CompilerError]) -> Vec<&'static str> {
        errors.iter().map(CompilerError::code).collect()
    }

    fn ambiguous(warnings: &[CompilerError]) -> usize {
        warnings
            .iter()
            .filter(|w| w.code() == "ambiguous-overload")
            .count()
    }

    /// R6: a call of N arguments reaches the overloads declaring N
    /// parameters, so a fixed-arity overload doesn't compete with a
    /// variadic one of more parameters, in either order.
    #[test]
    fn fixed_arity_overload_beats_a_longer_variadic_one() {
        for order in [
            "f fn\n  (x: Int): Str { \"fixed\" },\n  (x: Int, ...rest: Int): Str { \"variadic\" }\n",
            "f fn\n  (x: Int, ...rest: Int): Str { \"variadic\" },\n  (x: Int): Str { \"fixed\" }\n",
        ] {
            let source = format!("::test ns\n{order}r f(1)\ns f(1, 2)\n");
            let (errors, warnings) = check(&source);
            assert!(errors.is_empty(), "{order}: {errors:?}");
            assert_eq!(ambiguous(&warnings), 0, "{order}: {warnings:?}");
        }
    }

    /// R6: variadic overloads of different lengths don't compete either:
    /// the longest one the call fills runs.
    #[test]
    fn longest_filled_variadic_overload_runs() {
        let source = "::test ns
m fn
  (x: Int, ...rest: Int): Str { \"one\" },
  (x: Int, y: Int, ...rest: Int): Str { \"two\" }
a m(1)
b m(1, 2)
c m(1, 2, 3)
";
        let (errors, warnings) = check(source);
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(ambiguous(&warnings), 0, "{warnings:?}");
    }

    /// R6: overloads declaring the call's parameter count, fixed or
    /// variadic, do compete: the VM runs the last declared one.
    #[test]
    fn same_count_fixed_and_variadic_overloads_still_tie() {
        let source = "::test ns
h fn
  (x: Int): Str { \"fixed\" },
  (...xs: Int): Str { \"variadic\" }
r h(1)
";
        let (errors, warnings) = check(source);
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(ambiguous(&warnings), 1, "{warnings:?}");
    }

    /// R6: a call a fixed-arity overload's count reaches but its types
    /// refuse fails at run time, though a longer variadic overload would
    /// take it: the checker reports it.
    #[test]
    fn fixed_arity_overload_refusing_the_call_is_reported() {
        let source = "::test ns
a fn
  (x: Str): Str { \"fixed\" },
  (x: Int, ...rest: Int): Str { \"variadic\" }
r a(1)
";
        let (errors, _) = check(source);
        assert_eq!(codes(&errors), vec!["type-mismatch"], "{errors:?}");
    }

    /// M10: a match covering every member of a nullable union or variant,
    /// and null, never falls through, so it isn't nullable.
    #[test]
    fn exhaustive_nullable_union_and_variant_matches_are_not_nullable() {
        let source = "::test ns
Draft type { id: Int }
Paid type { id: Int, receipt: Str }
Order type Draft | Paid
Action enum { AddItem(Int), Clear }
x: Order? null
t1: Int match x { Draft => { \"d\" } Paid => { \"p\" } null => { \"n\" } }
y: Action.AddItem? null
t2: Int match y { Action.AddItem => { \"a\" } null => { \"n\" } }
";
        let (errors, warnings) = check(source);
        assert!(errors.is_empty(), "{errors:?}");
        let shown: Vec<String> = warnings
            .iter()
            .filter(|w| w.code() == "annotation-mismatch")
            .map(ToString::to_string)
            .collect();
        assert_eq!(shown.len(), 2, "{warnings:?}");
        assert!(shown.iter().all(|w| !w.contains("Str?")), "{shown:?}");
    }

    /// M12: a literal argument fits a mixed union's closed literal-union
    /// member only when that member lists it.
    #[test]
    fn literal_fits_only_the_mixed_union_listing_it() {
        let source = "::test ns
Status type \"a\" | \"b\"
Other type \"c\" | \"d\"
h fn
  (x: Status | Int): Str { \"si\" },
  (x: Other | Int): Str { \"oi\" }
a h(\"c\")
b h(\"a\")
";
        let (errors, warnings) = check(source);
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(ambiguous(&warnings), 0, "{warnings:?}");

        // An Int fits both: the last declared runs.
        let source = "::test ns
Status type \"a\" | \"b\"
Other type \"c\" | \"d\"
h fn
  (x: Status | Int): Str { \"si\" },
  (x: Other | Int): Str { \"oi\" }
c h(1)
";
        let (_, warnings) = check(source);
        assert_eq!(ambiguous(&warnings), 1, "{warnings:?}");
    }

    /// M9: a function a top-level binding's block defines is reachable by
    /// its name after the block, as at run time, whatever its signatures.
    #[test]
    fn block_local_functions_stay_bound_after_the_block() {
        let source = "::test ns
takes-int fn (n: Int): Int { n }
r {
  one fn (s: Str): Str { s }
  two fn (s: Str): Str { s }, (s: Str, t: Str): Str { s }
  one(\"a\")
}
y1 takes-int(one)
y2 takes-int(two)
";
        let (errors, _) = check(source);
        assert_eq!(
            codes(&errors),
            vec!["type-mismatch", "type-mismatch"],
            "{errors:?}"
        );
    }

    /// What a block at the top of a namespace binds is a name of the
    /// namespace. Code that runs later reads it wherever the block binds
    /// it: a function of the block calling itself or one declared further
    /// down, a function declared above the block, a lambda, a `where`
    /// predicate. The block's own statements read it once it is bound.
    #[test]
    fn block_names_resolve_in_code_that_runs_later() {
        let source = "::test ns
before fn (x: Int): Int { if(late(x), k, 0) }
r {
  fact fn (x: Int): Int { if(lte(x, 1), 1, mul(x, fact(sub(x, 1)))) }
  ev fn (x: Int): Bool { if(eq(x, 0), true, od(sub(x, 1))) }
  od fn (x: Int): Bool { if(eq(x, 0), false, ev(sub(x, 1))) }
  lam (x) { add(x, k) }
  Small type Int where lt(%, k)
  Checked type Int where late(%)
  k 5
  late fn (x: Int): Bool { gt(x, 0) }
  [fact(3), ev(2), lam(1), before(1)]
}
";
        let (errors, warnings) = check(source);
        assert!(errors.is_empty(), "{errors:?}");
        assert!(
            !codes(&warnings)
                .iter()
                .any(|code| code.starts_with("unresolved")),
            "{warnings:?}"
        );
        for (early, name) in [
            ("r {\n  a k\n  k 5\n  a\n}", "k"),
            (
                "r {\n  a late(1)\n  late fn (x: Int): Int { x }\n  a\n}",
                "late",
            ),
            ("a k\nr {\n  k 5\n  k\n}", "k"),
        ] {
            let (errors, _) = check(&format!("::test ns\n{early}\n"));
            assert_eq!(codes(&errors), vec!["unresolved-variable"], "{early}");
            let text = format!("{:?}", errors[0]);
            assert!(text.contains(&format!("'{name}'")), "{text}");
        }
    }
}

/// Functions and types declared in a function body are that body's alone
/// in the checker, as at run time.
mod block_local_scope {
    use super::*;

    fn check(source: &str) -> (Vec<CompilerError>, Vec<CompilerError>) {
        compile_files(&[("test.hot", source)])
    }

    fn codes(errors: &[CompilerError]) -> Vec<&'static str> {
        errors.iter().map(CompilerError::code).collect()
    }

    /// A type a body declares doesn't reach the namespace: `Meters(5)` at
    /// the top is the namespace's `Meters`, and `g` takes the namespace's
    /// `Pt` alone.
    #[test]
    fn a_local_type_leaves_the_namespace_type_alone() {
        let (errors, _) = check(
            "::test ns
Meters type Int
Pt type { x: Int }
f fn (): Any {
  Meters type { m: Int }
  Pt type { y: Str }
  [Meters({m: 1}), Pt({y: \"q\"})]
}
g fn (p: Pt): Int { p.x }
r [f(), Meters(5), g(Pt({x: 3}))]
",
        );
        assert!(errors.is_empty(), "{errors:?}");
    }

    /// A function a body declares doesn't reach another function, even
    /// from a block of the body, and its name in an error is as written.
    #[test]
    fn a_local_function_stays_in_its_function() {
        let (errors, _) = check(
            "::test ns
f fn (): Any {
  r {
    one fn (s: Str): Str { s }
    one(\"a\")
  }
  one(\"b\")
}
g fn (): Any { one(\"c\") }
",
        );
        assert_eq!(codes(&errors), vec!["unresolved-variable"], "{errors:?}");
        let text = format!("{errors:?}");
        assert!(text.contains("'one'") && !text.contains('@'), "{text}");
    }

    /// A local function can call one its body declares after it.
    #[test]
    fn a_local_function_reaches_a_later_one() {
        let (errors, _) = check(
            "::test ns
f fn (): Bool {
  ev fn (n: Int): Bool { if(eq(n, 0), true, od(sub(n, 1))) }
  od fn (n: Int): Bool { if(eq(n, 0), false, ev(sub(n, 1))) }
  ev(4)
}
",
        );
        assert!(errors.is_empty(), "{errors:?}");
    }

    /// A `where` predicate is checked wherever a value of its type is
    /// made, so it can call a function declared in its body, but not one
    /// that reads the body's variables.
    #[test]
    fn a_predicate_cannot_reach_a_variable_of_its_body() {
        let (errors, _) = check(
            "::test ns
f fn (n: Int): Any {
  small fn (x: Int): Bool { lt(x, 10) }
  S type Int where small(%)
  S(n)
}
",
        );
        assert!(errors.is_empty(), "{errors:?}");
        for helper in [
            "under fn (x: Int): Bool { lt(x, k) }",
            "inner fn (x: Int): Bool { lt(x, k) }\n  under fn (x: Int): Bool { inner(x) }",
        ] {
            let (errors, _) = check(&format!(
                "::test ns
f fn (k: Int): Any {{
  {helper}
  x: Int where under(%) 9
  x
}}
"
            ));
            assert_eq!(codes(&errors), vec!["invalid-constraint"], "{errors:?}");
            let text = format!("{errors:?}");
            assert!(text.contains("reads `k`") && !text.contains('@'), "{text}");
        }
        // A name the function binds itself is its own.
        let (errors, _) = check(
            "::test ns
f fn (k: Int): Any {
  under fn (x: Int): Bool {
    k 10
    lt(x, k)
  }
  x: Int where under(%) 9
  x
}
",
        );
        assert!(errors.is_empty(), "{errors:?}");
    }

    /// An error about a local type names the type as written.
    #[test]
    fn errors_name_a_local_type_as_written() {
        let (errors, _) = check(
            "::test ns
f fn (): Any {
  Pos type Int where gt(%, 0)
  Pos(-1)
}
",
        );
        assert_eq!(codes(&errors), vec!["constraint-violation"], "{errors:?}");
        let text = format!("{errors:?}");
        assert!(text.contains("`Pos`") && !text.contains('@'), "{text}");
    }

    /// The checker's findings for `body` in a function: with `types`
    /// declared in that body, then at the top of the namespace. Each is the
    /// errors' codes, then the warnings' that name a type, sorted.
    fn local_and_top(types: &str, body: &str) -> [Vec<&'static str>; 2] {
        let local = format!("::test ns\nf fn (): Any {{\n{types}\n{body}\n}}\n");
        let top = format!("::test ns\n{types}\nf fn (): Any {{\n{body}\n}}\n");
        [local, top].map(|source| {
            let (errors, warnings) = check(&source);
            let text = format!("{errors:?} {warnings:?}");
            assert!(!text.contains('@'), "{text}");
            let mut found = codes(&errors);
            found.extend(codes(&warnings).into_iter().filter(|code| {
                matches!(
                    *code,
                    "annotation-mismatch"
                        | "arm-never-matches"
                        | "unknown-field"
                        | "unknown-variant"
                )
            }));
            found.sort_unstable();
            found
        })
    }

    /// A `match` on an enum a body declares is checked against that enum's
    /// variants. Covering them all is exhaustive, in a `match` and in a
    /// `fn match`.
    #[test]
    fn a_match_on_a_local_enum_is_exhaustive() {
        let (errors, warnings) = check(
            "::test ns
f fn (): Int {
  Dir enum { Up, Down }
  Msg enum { Count(Int), Empty }
  go fn (d: Dir): Int { match d { Dir.Up => { 1 } Dir.Down => { 2 } } }
  g fn match (m: Msg): Int { Msg.Count => { 1 } Msg.Empty => { 0 } }
  add(go(Dir.Up), g(Msg.Empty))
}
",
        );
        // Only the checker's findings: the bytecode compiler has its own
        // rule about a body's type in a match pattern.
        assert!(
            !codes(&errors).contains(&"non-exhaustive-match"),
            "{errors:?}"
        );
        assert!(
            !codes(&warnings)
                .iter()
                .any(|code| matches!(*code, "arm-never-matches" | "unknown-variant")),
            "{warnings:?}"
        );
    }

    /// A `match` that leaves out a variant of a body's enum, or names one
    /// it doesn't have, is reported as for a top-level enum.
    #[test]
    fn a_match_on_a_local_enum_reports_what_it_misses() {
        let [local, top] = local_and_top(
            "Dir enum { Up, Down, Left }",
            "go fn (d: Dir): Int { match d { Dir.Up => { 1 } Dir.Dwn => { 2 } } }
g fn match (d: Dir): Int { Dir.Up => { 1 } }
[go(Dir.Up), g(Dir.Up)]",
        );
        assert_eq!(
            local,
            vec![
                "non-exhaustive-match",
                "non-exhaustive-match",
                "unknown-variant"
            ]
        );
        assert_eq!(local, top);
    }

    /// A type over a built-in one that a body declares reads as its base,
    /// as a top-level one does: an `Int` is a `Meters`, in a `Vec` too.
    #[test]
    fn a_local_alias_reads_as_its_base() {
        let [local, top] = local_and_top(
            "Meters type Int",
            "ws: Vec<Meters> [1, 2]
m: Meters 5
h fn (x: Meters): Meters { x }
[ws, m, h(5)]",
        );
        assert_eq!(local, Vec::<&str>::new());
        assert_eq!(local, top);
    }

    /// A value that isn't the base of a body's alias is reported.
    #[test]
    fn a_local_alias_refuses_another_type() {
        let [local, top] = local_and_top(
            "Meters type Int",
            "n: Meters \"bad\"
r fn (): Meters { \"bad\" }
[n, r()]",
        );
        assert_eq!(local, vec!["annotation-mismatch", "annotation-mismatch"]);
        assert_eq!(local, top);
    }

    /// The name of a type a body declares is the type, not a variable that
    /// shadows it: passed as a value it is the type's constructor, and a
    /// call of it that fits reports nothing.
    #[test]
    fn a_local_type_name_is_its_constructor() {
        let [local, top] = local_and_top(
            "Pt type { n: Int }
Dir enum { Up, Down }",
            "p Pt({n: 1})
[map([{n: 1}], Pt), p.n, Dir.Up]",
        );
        assert_eq!(local, Vec::<&str>::new());
        assert_eq!(local, top);
    }

    /// Calls and reads of a body's types are checked as a top-level
    /// type's are: a constructor's field and argument count, a variant's
    /// name, a field read.
    #[test]
    fn a_local_type_is_checked_as_a_top_level_one() {
        let [local, top] = local_and_top(
            "Pt type { n: Int }
Dir enum { Up, Down }",
            "a Pt({n: \"bad\"})
b Pt(1, 2, 3)
c Dir.Upp
p Pt({n: 1})
[a, b, c, p.typo]",
        );
        assert_eq!(
            local,
            vec![
                "arity-mismatch",
                "type-mismatch",
                "unknown-field",
                "unknown-variant"
            ]
        );
        assert_eq!(local, top);
    }

    /// So are a body's type with constructors of its own, a variant with a
    /// payload, and a record whose fields are other types of the body.
    #[test]
    fn a_local_type_checks_its_constructors_and_fields() {
        let [local, top] = local_and_top(
            "Lbl type Str
Lbl type fn (n: Int): Lbl { Lbl(Str(n)) }, (a: Int, b: Int): Lbl { Lbl(Str(add(a, b))) }",
            "[Lbl(1), Lbl(1, 2, 3), Lbl(true)]",
        );
        assert_eq!(local, vec!["arity-mismatch", "type-mismatch"]);
        assert_eq!(local, top);

        let [local, top] = local_and_top(
            "Circle type { radius: Dec }
Shape enum { Circle(Circle), Point, Tag(Str) }",
            "a Shape.Circle(radius: \"x\")
b Shape.Point(1)
c Shape.Tag(5)
[a, b, c]",
        );
        assert_eq!(
            local,
            vec!["arity-mismatch", "type-mismatch", "type-mismatch"]
        );
        assert_eq!(local, top);

        let [local, top] = local_and_top(
            "Pt type { n: Int }
Shape enum { Dot, Line }
Holder type { pt: Pt, shape: Shape }",
            "Holder({pt: \"bad\", shape: {bogus: 1}})",
        );
        assert_eq!(local, vec!["type-mismatch"]);
        assert_eq!(local, top);
    }

    /// A parameter or variable named as a body's type is still a variable:
    /// a call of it is not the type's constructor.
    #[test]
    fn a_variable_still_shadows_a_local_type() {
        let (errors, _) = check(
            "::test ns
f fn (): Any {
  Pt type { n: Int }
  g fn (Pt: Fn): Any { Pt(1, 2, 3) }
  h (Pt) { Pt(4, 5, 6) }
  [g((a, b, c) { a }), h((a, b, c) { b }), Pt({n: 1})]
}
k fn (): Any {
  Pt type { n: Int }
  p Pt({n: 1})
  Pt (a, b, c) { c }
  [p, Pt(1, 2, 3)]
}
",
        );
        assert!(errors.is_empty(), "{errors:?}");
    }

    /// Each of two types a body declares under one name is checked as
    /// itself, and named as written.
    #[test]
    fn same_named_local_types_are_checked_apart() {
        let (errors, _) = check(
            "::test ns
f fn (x: Int): Any {
  cond {
    gt(x, 0) => {
      P type { a: Int }
      P({a: \"bad\"})
    }
    => {
      P type { b: Str }
      P({b: 1})
    }
  }
}
",
        );
        assert_eq!(
            codes(&errors),
            vec!["type-mismatch", "type-mismatch"],
            "{errors:?}"
        );
        let text = format!("{errors:?}");
        assert!(
            text.contains("field `a`") && text.contains("field `b`") && !text.contains('@'),
            "{text}"
        );
    }

    /// The errors of `source` as text, after asserting each is an
    /// `invalid-constraint`.
    fn invalid_constraints(source: &str) -> Vec<String> {
        let (errors, _) = check(source);
        assert!(
            errors.iter().all(|e| e.code() == "invalid-constraint"),
            "{source}\n{errors:?}"
        );
        errors.iter().map(|e| format!("{e:?}")).collect()
    }

    /// `rejected` has one `invalid-constraint` for each of `reads`, in
    /// order and holding its text, and no other error. `twin`, the same
    /// program without the read, has no error at all.
    fn assert_body_reads(rejected: &str, reads: &[&str], twin: &str) {
        let found = invalid_constraints(rejected);
        assert_eq!(found.len(), reads.len(), "{rejected}\n{found:#?}");
        for (message, read) in found.iter().zip(reads) {
            assert!(message.contains(read), "{rejected}\nwant {read}\n{message}");
        }
        assert_ne!(rejected, twin);
        let (errors, _) = check(twin);
        assert!(errors.is_empty(), "{twin}\n{errors:?}");
    }

    #[test]
    fn pr409_r5_where_predicates_reject_direct_and_nested_body_reads() {
        // (the program, what each error says, the text to replace for the
        // twin, its replacement)
        let cases: [(&str, &[&str], &str, &str); 11] = [
            // A read inside a `cond` of the predicate's own lambda.
            (
                "::test ns\nf fn (limit: Int): Any {\n  Pos type Int where (x) { cond { lt(x, limit) => { true } => { false } } }\n  Pos(5)\n}\n",
                &["reads `limit` of the body it is written in"],
                "lt(x, limit)",
                "lt(x, 10)",
            ),
            // A parameter that hides a namespace value. Renamed, the
            // predicate reads the namespace's `limit`.
            (
                "::test ns\nlimit 100\nf fn (limit: Int): Any {\n  Pos type Int where lt(%, limit)\n  Pos(50)\n}\n",
                &["reads `limit` of the body it is written in"],
                "f fn (limit: Int)",
                "f fn (cap: Int)",
            ),
            // A parameter that hides a core function, read as a value.
            (
                "::test ns\nf fn (max: Int): Any {\n  Pos type Int where lt(%, max)\n  Pos(5)\n}\n",
                &["reads `max` of the body it is written in"],
                "lt(%, max)",
                "lt(%, 9)",
            ),
            // A function declared in `g`, itself declared in `f`.
            (
                "::test ns\nf fn (): Any {\n  g fn (k: Int): Any {\n    under fn (x: Int): Bool { lt(x, k) }\n    S type Int where under(%)\n    S(5)\n  }\n  g(3)\n}\n",
                &["calls `under`, which reads `k` of the body it is declared in"],
                "lt(x, k)",
                "lt(x, 9)",
            ),
            // The body of a lambda bound at the top of a namespace.
            (
                "::test ns\ng (k: Int) {\n  under fn (x: Int): Bool { lt(x, k) }\n  S type Int where under(%)\n  S(5)\n}\n",
                &["calls `under`, which reads `k` of the body it is declared in"],
                "lt(x, k)",
                "lt(x, 9)",
            ),
            // A match arm's binding.
            (
                "::test ns\nf fn (m: Result): Any {\n  match m {\n    Result.Ok(k) => {\n      under fn (x: Int): Bool { lt(x, k) }\n      S type Int where under(%)\n      S(5)\n    }\n    Result.Err(e) => { 0 }\n  }\n}\n",
                &["calls `under`, which reads `k` of the body it is declared in"],
                "lt(x, k)",
                "lt(x, 9)",
            ),
            // The parameter of an inner lambda doesn't hide a read of the
            // body's `k` outside it. The twin's `k` is the lambda's alone.
            (
                "::test ns\nf fn (k: Int): Any {\n  under fn (x: Int): Bool {\n    id (k) { k }\n    lt(x, k)\n  }\n  x: Int where under(%) 9\n  x\n}\n",
                &["calls `under`, which reads `k` of the body it is declared in"],
                "lt(x, k)",
                "lt(x, id(10))",
            ),
            // A custom constructor's precondition, through a function.
            (
                "::test ns\nf fn (limit: Int): Any {\n  under fn (x: Int): Bool { lt(x, limit) }\n  Qt type { x: Int }\n  Qt type fn (x: Int) where under(%.x) : Qt { Qt({x: x}) }\n  Qt(50)\n}\n",
                &["calls `under`, which reads `limit` of the body it is declared in"],
                "lt(x, limit)",
                "lt(x, 9)",
            ),
            // A custom constructor's precondition, directly.
            (
                "::test ns\nf fn (limit: Int): Any {\n  Pt type { x: Int }\n  Pt type fn (x: Int) where lt(%.x, limit) : Pt { Pt({x: x}) }\n  Pt(50)\n}\n",
                &["reads `limit` of the body it is written in"],
                "lt(%.x, limit)",
                "lt(%.x, 9)",
            ),
            // A custom constructor's return type.
            (
                "::test ns\nf fn (k: Int): Any {\n  under fn (x: Int): Bool { lt(x, k) }\n  Pt type { x: Int }\n  Pt type fn (x: Int): Pt where under(%.x) { Pt({x: x}) }\n  Pt(5)\n}\n",
                &["calls `under`, which reads `k` of the body it is declared in"],
                "lt(x, k)",
                "lt(x, 9)",
            ),
            // A function's return type naming its own parameter.
            (
                "::test ns\nlimit 100\nf fn (limit: Int): Int where lt(%, limit) { 5 }\n",
                &["reads `limit` of the body it is written in"],
                "f fn (limit: Int)",
                "f fn (cap: Int)",
            ),
        ];
        for (rejected, reads, from, to) in cases {
            assert_body_reads(rejected, reads, &rejected.replace(from, to));
        }
    }

    /// Every way a predicate can name a variable is a read of it: a spread,
    /// an index of a call's result, a variable a deep set made the body's,
    /// and the bindings of a `parallel` block, for each other and after it.
    #[test]
    fn a_predicate_reads_a_body_variable_however_it_names_it() {
        let cases: [(&str, &[&str], &str, &str); 10] = [
            (
                "::test ns\nallowed [50]\nf fn (allowed: Vec): Any {\n  T type Int where in(%, [...allowed, 0])\n  T(50)\n}\n",
                &["reads `allowed` of the body it is written in"],
                "f fn (allowed: Vec)",
                "f fn (other: Vec)",
            ),
            (
                "::test ns\nallowed [50]\nf fn (allowed: Vec): Any {\n  ok fn (x: Int): Bool { in(x, [...allowed, 0]) }\n  T type Int where ok(%)\n  T(50)\n}\n",
                &["calls `ok`, which reads `allowed` of the body it is declared in"],
                "f fn (allowed: Vec)",
                "f fn (other: Vec)",
            ),
            (
                "::test ns\ni 1\nopts fn (): Vec { [1, 100] }\nf fn (i: Int): Any {\n  T type Int where lt(%, opts()[i])\n  T(50)\n}\n",
                &["reads `i` of the body it is written in"],
                "f fn (i: Int)",
                "f fn (j: Int)",
            ),
            (
                "::test ns\ni 1\nopts fn (): Vec { [1, 100] }\nf fn (i: Int): Any {\n  under fn (x: Int): Bool { lt(x, opts()[i]) }\n  T type Int where under(%)\n  T(50)\n}\n",
                &["calls `under`, which reads `i` of the body it is declared in"],
                "f fn (i: Int)",
                "f fn (j: Int)",
            ),
            // An index of a call's result inside a Vec literal.
            (
                "::test ns\ni 1\nopts fn (): Vec { [1, 100] }\nf fn (i: Int): Any {\n  T type Int where in(%, [opts()[i]])\n  T(50)\n}\n",
                &["reads `i` of the body it is written in"],
                "f fn (i: Int)",
                "f fn (j: Int)",
            ),
            (
                "::test ns\nconfig {limit: 100}\nf fn (): Any {\n  config.limit 1\n  T type Int where lt(%, config.limit)\n  T(50)\n}\n",
                &["reads `config` of the body it is written in"],
                "  config.limit 1\n",
                "",
            ),
            (
                "::test ns\na 100\nf fn (): Any {\n  r parallel {\n    a 1\n    b: Int where lt(%, a) 50\n  }\n  r\n}\n",
                &["reads `a` of the body it is written in"],
                "    a 1\n",
                "    c 1\n",
            ),
            // A binding of the block declared after the one that reads it.
            (
                "::test ns\na 100\nf fn (): Any {\n  r parallel {\n    b: Int where lt(%, a) 50\n    a 1\n  }\n  r\n}\n",
                &["reads `a` of the body it is written in"],
                "    a 1\n",
                "    c 1\n",
            ),
            // After the block.
            (
                "::test ns\na 100\nf fn (): Any {\n  r parallel {\n    a 1\n    b 2\n  }\n  T type Int where lt(%, a)\n  [r, T(50)]\n}\n",
                &["reads `a` of the body it is written in"],
                "    a 1\n",
                "    c 1\n",
            ),
            // A block's variable lasts to the end of the body around it.
            (
                "::test ns\nlimit 100\nf fn (): Any {\n  r {\n    limit 1\n    limit\n  }\n  T type Int where lt(%, limit)\n  [r, T(50)]\n}\n",
                &["reads `limit` of the body it is written in"],
                "    limit 1\n    limit\n",
                "    cap 1\n    cap\n",
            ),
        ];
        for (rejected, reads, from, to) in cases {
            assert_body_reads(rejected, reads, &rejected.replace(from, to));
        }
    }

    /// A parameter's predicate names another parameter through a spread or
    /// an index too. A lambda's parameter of that name is the lambda's.
    #[test]
    fn a_parameter_predicate_names_another_parameter_however_it_names_it() {
        let spread = "::test ns
allowed [1]
h fn (x: Int where in(%, [...allowed]), allowed: Vec): Int { x }
";
        assert_body_reads(
            spread,
            &["parameter `x` of `h` uses `allowed`, another parameter"],
            &spread.replace(", allowed: Vec)", ", other: Vec)"),
        );
        let index = "::test ns
xs [1]
i 0
h fn (x: Int where lt(%, xs[i]), i: Int): Int { x }
";
        assert_body_reads(
            index,
            &["parameter `x` of `h` uses `i`, another parameter"],
            &index.replace(", i: Int)", ", j: Int)"),
        );
        let (errors, _) = check(
            "::test ns
k fn (x: Vec where all(%, (y) { gt(y, 0) }), y: Int): Int { y }
",
        );
        assert!(errors.is_empty(), "{errors:?}");
    }

    /// An argument-list precondition reads a parameter as `%.name`. Named
    /// bare, the parameter isn't there when the precondition runs.
    #[test]
    fn a_precondition_cant_name_its_parameter_bare() {
        let rejected = "::test ns
limit 100
j fn (limit: Int) where lt(%.limit, limit) : Int { 50 }
g fn (k: Int): Any {
  h fn (limit: Int) where lt(%.limit, limit) : Int { 50 }
  h(1)
}
";
        let bare = "reads the parameter `limit` by its name";
        assert_body_reads(
            rejected,
            &[bare, bare],
            &rejected.replace(
                "(limit: Int) where lt(%.limit, limit)",
                "(n: Int) where lt(%.n, limit)",
            ),
        );
        let found = invalid_constraints(rejected);
        assert!(found[0].contains("write `%.limit`"), "{found:#?}");
    }

    /// A precondition reaches its parameters through `%` alone, so a name
    /// it calls is the function of that name outside the function, whatever
    /// the parameters are named: at the top of a namespace, in a body and
    /// in a block.
    #[test]
    fn pr409_r6_a_precondition_calls_the_function_a_parameter_is_named_as() {
        let signatures = "g fn (in: Vec, value: Int) where in(%.value, %.in): Int { value }
i fn (length: Int, xs: Vec) where eq(length(%.xs), %.length): Int { length }
j fn (first: Int, xs: Vec) where eq(first(%.xs), %.first): Int { first }
k fn (not: Bool, x: Int) where not(lt(%.x, 0)): Int { x }
m fn (sha: Str, s: Str) where eq(sha(%.s), %.sha): Str { s }
own fn (ok: Bool, x: Int) where ok(%.x): Int { x }";
        let head = "::test ns\nsha ::hot::hash/sha256\nok fn (x: Int): Bool { gt(x, 0) }\n";
        let calls = "[g([1], 1), i(1, [1]), j(1, [1]), k(true, 1), m(\"a\", \"b\"), own(true, 1)]";
        for source in [
            format!("{head}{signatures}\nr {calls}\n"),
            format!("{head}f fn (v: Int): Any {{\n{signatures}\n{calls}\n}}\n"),
            format!("{head}r {{\n{signatures}\n{calls}\n}}\n"),
        ] {
            let (errors, _) = check(&source);
            assert!(errors.is_empty(), "{source}\n{errors:?}");
        }
    }

    /// A parameter a precondition calls that is no function outside is a
    /// read of the parameter, reported as one. A variable of the body
    /// around a function is that body's in the function's precondition, as
    /// in any predicate written there.
    #[test]
    fn pr409_r6_a_precondition_cant_call_its_parameter() {
        let rejected = "::test ns
limit 100
a fn (p: Fn, x: Int) where p(%.x): Int { x }
b fn (limit: Int, x: Int) where limit(%.x): Int { x }
c fn (length: Int, xs: Vec) where gt(length(map(%.xs, length)), 0): Int { 1 }
f fn (v: Int): Any {
  h fn (p: Fn, x: Int) where p(%.x): Int { x }
  h((n) { true }, v)
}
";
        let found = invalid_constraints(rejected);
        let parameters = ["p", "limit", "length", "p"];
        assert_eq!(found.len(), parameters.len(), "{found:#?}");
        for (message, parameter) in found.iter().zip(parameters) {
            assert!(
                message.contains(&format!("reads the parameter `{parameter}` by its name"))
                    && message.contains(&format!("write `%.{parameter}`"))
                    && !message.contains("of the body"),
                "{message}"
            );
        }

        let hidden = "::test ns
f fn (xs: Vec): Any {
  length length(xs)
  h fn (length: Int, ys: Vec) where eq(length(%.ys), %.length): Int { 1 }
  [length, h(1, xs)]
}
";
        assert_body_reads(
            hidden,
            &["reads `length` of the body it is written in"],
            &hidden
                .replace("length length(xs)", "n length(xs)")
                .replace("[length,", "[n,"),
        );
    }

    /// A call of a type declared in a body runs the constructors its
    /// arguments choose: fields, as one Map or by name, go to the default
    /// constructor unless a constructor takes a Map.
    #[test]
    fn pr409_r6_a_predicate_reads_through_the_constructor_its_call_runs() {
        let source = |predicate: &str| {
            format!(
                "::test ns
f fn (q: Int): Any {{
  k 5
  P type {{ x: Int }}
  P type fn (x: Int): P {{ P({{x: add(x, k)}}) }}, (a: Int, b: Int): P {{ P({{x: a}}) }}
  M type {{ x: Int }}
  M type fn (m: Map): M {{ M({{x: add(m.x, k)}}) }}
  T type Int where {predicate}
  is-ok(T(q))
}}
"
            )
        };
        for runs_none in ["is-ok(P({x: %}))", "is-ok(P(x: %))", "is-ok(P(%, 2))"] {
            let (errors, _) = check(&source(runs_none));
            assert!(errors.is_empty(), "{runs_none}\n{errors:?}");
        }
        for (reads_k, through) in [
            ("is-ok(P(%))", "P"),
            ("is-ok(M({x: %}))", "M"),
            ("is-ok(first(map([%], P)))", "P"),
        ] {
            let found = invalid_constraints(&source(reads_k));
            assert_eq!(found.len(), 1, "{reads_k}\n{found:#?}");
            assert!(
                found[0].contains(&format!(
                    "calls `{through}`, which reads `k` of the body it is declared in"
                )),
                "{found:#?}"
            );
        }
    }

    /// A function declared before a variable of its body is bound was
    /// compiled without it: a call by the variable's name is to the
    /// function of that name outside the body. It still reads the variable
    /// once the body has bound it.
    #[test]
    fn pr409_r6_a_helper_declared_before_a_variable_calls_the_outer_function() {
        let (errors, _) = check(
            "::test ns
f fn (x: Int): Any {
  ok-len fn (s: Str): Bool { gt(length(s), 0) }
  T type Str where ok-len(%)
  length 5
  [T(\"abc\"), length]
}
",
        );
        assert!(errors.is_empty(), "{errors:?}");

        let read = "::test ns
later 99
f fn (x: Int): Any {
  under fn (v: Int): Bool { lt(v, later) }
  T type Int where under(%)
  later 7
  [T(5), later]
}
";
        assert_body_reads(
            read,
            &["calls `under`, which reads `later` of the body it is declared in"],
            &read
                .replace("later 7", "bound 7")
                .replace("[T(5), later]", "[T(5), bound]"),
        );

        // Bound before the helper, the name is the body's variable in it.
        let before = "::test ns
f fn (x: Int): Any {
  length 5
  ok-len fn (s: Str): Bool { gt(length(s), 0) }
  T type Str where ok-len(%)
  [T(\"abc\"), length]
}
";
        let found = invalid_constraints(before);
        assert_eq!(found.len(), 1, "{found:#?}");
        assert!(
            found[0].contains("calls `ok-len`, which reads `length` of the body"),
            "{found:#?}"
        );
    }

    /// Two blocks at the top of a namespace may each declare a function
    /// under one name. A call in a block is checked against the block's
    /// own: its literals, and the count of its arguments.
    #[test]
    fn pr409_r6_a_block_function_is_checked_as_its_own_block_declares_it() {
        let blocks = |first: &str, second: &str| {
            format!(
                "::test ns
r1 {{
  pc fn (n: Int where gt(%, 0)): Int {{ n }}
  two fn (a: Int, b: Int): Any {{ [a, b] }}
  {first}
}}
r2 {{
  pc fn (n: Int where gt(%, 10)): Int {{ n }}
  two fn (a: Int): Any {{ a }}
  {second}
}}
"
            )
        };
        let (errors, _) = check(&blocks("[pc(2), two(1, 2)]", "[pc(20), two(1)]"));
        assert!(errors.is_empty(), "{errors:?}");

        let (errors, _) = check(&blocks("pc(0)", "pc(5)"));
        assert_eq!(
            codes(&errors),
            vec!["constraint-violation", "constraint-violation"],
            "{errors:?}"
        );
        let text: Vec<String> = errors.iter().map(|e| format!("{e:?}")).collect();
        assert!(text[0].contains("0 fails `gt(%, 0)`"), "{text:#?}");
        assert!(text[1].contains("5 fails `gt(%, 10)`"), "{text:#?}");

        let (errors, _) = check(&blocks("two(1)", "two(1, 2)"));
        assert_eq!(
            codes(&errors),
            vec!["arity-mismatch", "arity-mismatch"],
            "{errors:?}"
        );
        let text: Vec<String> = errors.iter().map(|e| format!("{e:?}")).collect();
        assert!(
            text[0].contains("Function 'two' expects 2 arguments, but 1 were provided"),
            "{text:#?}"
        );
        assert!(
            text[1].contains("Function 'two' expects 1 arguments, but 2 were provided"),
            "{text:#?}"
        );

        // Its signature is checked whichever block declares it.
        let (errors, _) = check(
            "::test ns
r1 {
  lz fn (lazy a: Int where gt(%, 0)): Any { 1 }
  1
}
r2 {
  lz fn (a: Int): Any { 1 }
  1
}
",
        );
        assert_eq!(codes(&errors), vec!["unsupported-constraint"], "{errors:?}");
    }

    /// A message shows a declaration of a body by its written name, and
    /// leaves what the program wrote as text alone: a template literal in
    /// the source it quotes reads like the name of `user` in `host`.
    #[test]
    fn pr409_r6_a_message_leaves_template_text_alone() {
        let (errors, _) = check(
            "::test ns
host fn (x: Any): Any {
  user fn (s: Str): Bool { ::hot::env/get(s, \"user@host.io\") }
  Mail type Str where and(ne(%, `user@host.com`), user(%))
  Mail(x)
}
",
        );
        assert_eq!(codes(&errors), vec!["impure-constraint"], "{errors:?}");
        let message = format!("{:?}", errors[0]);
        assert!(
            message.contains(
                "predicate `and(ne(%, `user@host.com`), user(%))` calls `::hot::env/get` (through `::test/user`, `::hot::env/get`)"
            ),
            "{message}"
        );
    }

    /// A Map goes to a record's default constructor unless a constructor
    /// of the record's own takes a Map by the compiler's rule: one
    /// parameter typed `Map`. An alias of `Map` doesn't make one.
    #[test]
    fn pr409_r6_a_map_argument_is_checked_by_the_constructor_it_goes_to() {
        let source = "::test ns
Conf type Map
R type { a: Int }
R type fn (c: Conf): R { R({a: 1}) }
S type { a: Int }
S type fn (m: Map): S { S({a: 2}) }
r [R({a: 5}).a, S({b: 5}).a, R({b: 5})]
";
        let (errors, _) = check(source);
        assert_eq!(codes(&errors), vec!["missing-field"], "{errors:?}");
        assert!(format!("{:?}", errors[0]).contains("`R` requires field `a`"));
        let (errors, _) = check(&source.replace(", R({b: 5})]", "]"));
        assert!(errors.is_empty(), "{errors:?}");
    }

    /// What a body binds is its own: a `cond` branch's variable ends with
    /// the branch, a function's own block and `parallel` bindings are not
    /// the body's around it, and a block in no function binds names of its
    /// namespace.
    #[test]
    fn a_predicate_reads_what_is_not_the_bodys() {
        for source in [
            // `limit` after the `cond` is the namespace's.
            "::test ns\nlimit 100\nf fn (x: Int): Any {\n  r cond {\n    gt(x, 0) => {\n      limit 1\n      limit\n    }\n    => { 0 }\n  }\n  T type Int where lt(%, limit)\n  [r, T(50)]\n}\n",
            // `k` in `h` is its own `parallel` binding, not the `k` of `f`.
            "::test ns\nf fn (k: Int, v: Int): Any {\n  h fn (x: Int): Bool {\n    r parallel {\n      k add(x, 1)\n      j gt(k, 1)\n    }\n    r.j\n  }\n  T type Int where h(%)\n  T(v)\n}\n",
            // `limit` in `ok` is its own, bound in a block.
            "::test ns\nf fn (limit: Int, v: Int): Any {\n  ok fn (x: Int): Bool {\n    r {\n      limit 1\n      limit\n    }\n    lt(x, limit)\n  }\n  T type Int where ok(%)\n  [limit, T(v)]\n}\n",
        ] {
            let (errors, _) = check(source);
            assert!(errors.is_empty(), "{source}\n{errors:?}");
        }
        // `n` is a name of the namespace, bound when the block runs. The
        // predicate reads it as a function would, and as a predicate at the
        // top of the namespace does; the block's own code can't read it
        // before it is bound.
        let (errors, _) = check("::test ns\nr {\n  n 5\n  x: Int where gt(%, n) 10\n  x\n}\n");
        assert!(errors.is_empty(), "{errors:?}");
        let (errors, _) = check("::test ns\nr {\n  x n\n  n 5\n  x\n}\n");
        assert_eq!(codes(&errors), vec!["unresolved-variable"], "{errors:?}");
    }

    /// In a body, a name is the body's variable where one has it, in call
    /// position too: `length(%)` under `length length(xs)` calls the
    /// variable, which the predicate can't read. The error says how to
    /// reach the function.
    #[test]
    fn a_body_variable_hides_a_function_in_a_predicate() {
        let direct = "::test ns
f fn (xs: Vec): Any {
  length length(xs)
  NonEmpty type Vec where gt(length(%), 0)
  [length, NonEmpty(xs)]
}
";
        assert_body_reads(
            direct,
            &["reads `length` of the body it is written in"],
            &direct
                .replace("length length(xs)", "n length(xs)")
                .replace("[length,", "[n,"),
        );
        let found = invalid_constraints(direct);
        assert!(
            found[0].contains(
                "which hides the function `length`: rename the variable, or declare the constrained type at the top of the namespace"
            ),
            "{found:#?}"
        );

        // A parameter that hides a function of the namespace.
        let parameter = "::test ns
check fn (x: Int): Bool { gt(x, 0) }
f fn (check: Bool, v: Int): Any {
  Pos type Int where check(%)
  [check, Pos(v)]
}
";
        assert_body_reads(
            parameter,
            &["reads `check` of the body it is written in"],
            &parameter
                .replace("f fn (check: Bool,", "f fn (on: Bool,")
                .replace("[check,", "[on,"),
        );
        let found = invalid_constraints(parameter);
        assert!(found[0].contains("rename the variable"), "{found:#?}");

        // Through a function declared in the body.
        let through = "::test ns
f fn (max: Int, v: Int): Any {
  ok fn (x: Int): Bool { lte(x, max(10, 20)) }
  Pos type Int where ok(%)
  [max, Pos(v)]
}
";
        assert_body_reads(
            through,
            &["calls `ok`, which reads `max` of the body it is declared in"],
            &through
                .replace("f fn (max: Int,", "f fn (top: Int,")
                .replace("[max,", "[top,"),
        );
        let found = invalid_constraints(through);
        assert!(
            found[0].contains("rename the variable, or declare `ok` at the top of the namespace"),
            "{found:#?}"
        );

        // On a parameter, where the other parameter is the variable.
        let on_parameter = "::test ns
conv fn (in: Str, mode: Str where in(%, [\"fast\", \"slow\"])): Str { mode }
";
        assert_body_reads(
            on_parameter,
            &["uses `in`, another parameter"],
            &on_parameter.replace("conv fn (in: Str,", "conv fn (text: Str,"),
        );
        let found = invalid_constraints(on_parameter);
        assert!(found[0].contains("rename the parameter"), "{found:#?}");

        // A precondition reaches the parameters through `%` alone, so the
        // name it calls is the function.
        let (errors, _) = check(
            "::test ns
conv fn (in: Str, mode: Str) where in(%.mode, [\"fast\", \"slow\"]) : Str { mode }
",
        );
        assert!(errors.is_empty(), "{errors:?}");

        // A variable that holds a function is the predicate's to call no
        // more than any other: there is nothing to rename it for.
        let found = invalid_constraints(
            "::test ns
f fn (limit: Int): Any {
  under (x) { lt(x, limit) }
  T type Int where under(%)
  T(5)
}
",
        );
        assert_eq!(found.len(), 1, "{found:#?}");
        assert!(
            found[0].contains("reads `under` of the body it is written in")
                && found[0].contains("check the value in the body instead"),
            "{found:#?}"
        );
    }

    /// A predicate is impure through the constructor its call runs, and
    /// through no other: named arguments and a Map literal go to a record's
    /// default constructor unless a constructor of its own takes a Map.
    #[test]
    fn a_predicate_is_impure_through_the_constructor_it_runs() {
        let impure = |call: &str, constructor: &str| {
            let (errors, _) = check(&format!(
                "::test ns
P type {{ x: Int }}
P type fn {constructor}: P {{
  println(\"made\")
  P({{x: 1}})
}}
T type Int where is-ok({call})
"
            ));
            let found = codes(&errors);
            if let Some(error) = errors.first() {
                let text = format!("{error:?}");
                assert!(
                    text.contains("calls `::hot::io/println` (through `::test/P`"),
                    "{text}"
                );
            }
            found
        };
        // `(x: Int)` takes neither form: both reach the default constructor.
        assert!(impure("P(x: %)", "(x: Int)").is_empty());
        assert!(impure("P({x: %})", "(x: Int)").is_empty());
        // A plain argument reaches it.
        assert_eq!(impure("P(%)", "(x: Int)"), vec!["impure-constraint"]);
        // No constructor of two parameters is run by one argument.
        assert!(impure("P(%)", "(x: Int, y: Int)").is_empty());
        assert_eq!(
            impure("P(%, 1)", "(x: Int, y: Int)"),
            vec!["impure-constraint"]
        );
        // A constructor that takes a Map takes both forms.
        assert_eq!(impure("P({x: %})", "(m: Map)"), vec!["impure-constraint"]);
        assert_eq!(
            impure("P({x: %})", "(m: Str | Map<Str, Int>)"),
            vec!["impure-constraint"]
        );
    }

    /// A constructor's signature is checked as a function's is: a refined
    /// `lazy` parameter, a precondition beside `lazy` parameters, and a
    /// parameter's predicate that names another parameter. Each error is
    /// located, and they come in source order.
    #[test]
    fn constructor_signatures_are_checked_in_source_order() {
        let source = "::test ns
P type { x: Int }
P type fn (lazy x: Int where gt(%, 0)): P { P({x: do(x)}) }
f fn (): Any {
  Q type { x: Int }
  Q type fn (lazy x: Int where gt(%, 0)): Q { Q({x: do(x)}) }
  R type { x: Int }
  R type fn (lazy x: Int, y: Int) where gt(%.y, 0) : R { R({x: do(x)}) }
  g fn (lazy x: Int where gt(%, 0)): Int { do(x) }
  1
}
S type { x: Int }
S type fn (x: Int where lt(%, y), y: Int): S { S({x: x}) }
";
        let expected = [
            ("unsupported-constraint", "Parameter `x` of `P` is lazy", 3),
            ("unsupported-constraint", "Parameter `x` of `Q` is lazy", 6),
            ("unsupported-constraint", "`R` has lazy parameters", 8),
            ("unsupported-constraint", "Parameter `x` of `g` is lazy", 9),
            (
                "invalid-constraint",
                "parameter `x` of `S` uses `y`, another parameter",
                13,
            ),
        ];
        // The same on every compile.
        for _ in 0..3 {
            let (errors, _) = check(source);
            let found: Vec<(&str, String, Option<usize>)> = errors
                .iter()
                .map(|e| (e.code(), format!("{e:?}"), e.location().map(|l| l.line)))
                .collect();
            assert_eq!(found.len(), expected.len(), "{found:#?}");
            for ((code, text, line), (want_code, want_text, want_line)) in
                found.iter().zip(expected)
            {
                assert_eq!(*code, want_code, "{found:#?}");
                assert!(text.contains(want_text), "{found:#?}");
                assert_eq!(*line, Some(want_line), "{found:#?}");
            }
        }

        // Without `lazy`, and with a precondition to relate the
        // parameters, the same constructors are fine.
        let (errors, _) = check(
            "::test ns
P type { x: Int }
P type fn (x: Int where gt(%, 0)): P { P({x: x}) }
f fn (): Any {
  R type { x: Int }
  R type fn (x: Int, y: Int) where gt(%.y, 0) : R { R({x: x}) }
  1
}
S type { x: Int }
S type fn (x: Int, y: Int) where lt(%.x, %.y) : S { S({x: x}) }
",
        );
        assert!(errors.is_empty(), "{errors:?}");
    }

    /// A refined primitive type in a union arm is matched by its predicate,
    /// as it is in an arm of its own, and warns the same.
    #[test]
    fn a_union_arm_warns_of_a_refined_primitive_type() {
        let source = "::test ns
Pos type Int where gt(%, 0)
f fn (x: Any): Str {
  match x {
    Null | Pos => { \"pos-or-null\" }
    _ => { \"other\" }
  }
}
";
        let representation = |source: &str| -> Vec<String> {
            let (errors, warnings) = check(source);
            assert!(errors.is_empty(), "{errors:?}");
            warnings
                .iter()
                .filter(|w| w.code() == "where-changes-representation")
                .map(|w| format!("{w:?}"))
                .collect()
        };
        let found = representation(source);
        assert_eq!(found.len(), 1, "{found:#?}");
        assert!(
            found[0].contains("`Pos` has a `where` clause"),
            "{found:#?}"
        );
        // An unrefined type has a tag to match.
        let plain = source.replace("Pos type Int where gt(%, 0)", "Pos type Int");
        assert!(representation(&plain).is_empty());
    }

    #[test]
    fn pr409_r5_value_bindings_do_not_shadow_local_types_in_annotations() {
        let (errors, _) = check(
            "::test ns
Pt type Str
f fn (): Any {
  Pt type { n: Int }
  p Pt({n: 1})
  Pt 42
  q: Pt p
  Dir enum { Up, Down }
  go fn (Dir: Dir): Int {
    match Dir { Dir.Up => { 1 } Dir.Down => { 2 } }
  }
  [q.n, Pt, go(Dir.Up)]
}
",
        );
        assert!(errors.is_empty(), "{errors:?}");
    }
}
