---
description: "Use Hot flows for sequential logic, conditionals, matches, parallel work, and branch-based execution."
---

# Flows

Flows are expressions that control how their contents execute and how their
results are collected. Ordinary function bodies use a serial flow. Conditional,
matching, and parallel flows make alternative execution strategies explicit.

## Flow Types

| Flow | Description |
|------|-------------|
| `serial` | Execute sequentially (default) |
| `parallel` | Execute concurrently |
| `cond` | First matching branch wins |
| `cond-all` | All matching branches execute |
| `match` | Pattern match on types and values |
| `match-all` | All matching type/value patterns execute |
| `\|>` | Pipe data through transformations |

## Two Ways to Use Flows

Every block flow (`serial`, `parallel`, `cond`, `cond-all`, `match`, `match-all`) can be used in two ways (pipes `|>` are inline expressions only):

**1. With `fn`** — defines a function whose body uses that flow's scheduling
and result rules:

{{snippet:flows#flow-as-modifier}}

**2. As an inline expression** — provides local control flow:

{{snippet:flows#flow-inline}}

The examples below show both approaches.

## Serial Flow (Default)

Without a flow specifier, functions execute sequentially, returning the last value:

{{snippet:flows#serial-basic}}

{{result:flows#serial-basic}}

You can make it explicit with `serial`:

{{snippet:flows#serial-explicit}}

## Parallel Flow

Request dependency-aware concurrency with `parallel`:

{{snippet:flows#parallel-function}}

{{result:flows#parallel-function}}

Parallelism is explicit: Hot never changes an ordinary serial body into a
parallel one. Within a `parallel` flow, dependency scheduling is automatic.

`parallel`, `cond-all`, and `match-all` naturally return all branch results.
Use `All<Map>` or `All<Vec>` when declaring that collected shape explicitly.
A plain annotation such as `: Map` or `: Int` opts a naturally collect-all flow
out of collection and describes its single final value instead.

### When to Use Parallel

Use `parallel` when:
- Operations involve I/O (HTTP, database, file system)
- You want to speed up multiple slow operations

Hot automatically analyzes dependencies and executes in "levels" - variables at the same level run concurrently, but levels execute in order:

<!-- hot-check: assume ::api -->
```hot
// Parallel with automatic dependency resolution
enrich-user fn parallel (id: Str): All<Map> {
  user ::api/get-user(id)           // Level 0
  orders ::api/get-orders(user.id)  // Level 1 (depends on user)
  prefs ::api/get-prefs(user.id)    // Level 1 (depends on user)
  summary build-summary(orders, prefs) // Level 2 (depends on orders, prefs)
}
// user runs first, then orders+prefs run in parallel, then summary
```

Dependency analysis follows references between Hot bindings. It cannot infer
conflicts in external state. Independent branches that write the same database
row, file, or remote resource may race even when no Hot value connects them.

A branch that returns an `Err` value keeps it in its own slot, and its siblings
still run. Only a halt stops the flow: a `fail()`, or an `Err` that other code
consumes. Sibling work that already started cannot be rolled back
automatically, so independently scheduled side effects should be idempotent or
explicitly coordinated.

## Conditional Flow

Use `cond` for conditional branching. The first matching condition wins:

{{snippet:flows#cond-classify}}

{{result:flows#cond-classify}}

The `=>` arrow separates the condition from the result. A branch without a condition is the default case.

A `cond` or `cond-all` body holds only branches, so every condition needs its
`=>`. A line without one is a parse error. Bind names before the flow, or
inside a branch's block.

Conditions are checked for **truthiness**: any value that isn't `false`, `null`, or an Err is considered true — including `0`, `""`, `[]`, and `{}`. The same rule backs `and`, `or`, `not`, and `is-truthy`; test emptiness explicitly with `is-empty`. This means you can use values directly as conditions:

{{snippet:flows#cond-truthy}}

{{result:flows#cond-truthy}}

### Multiple Conditions

{{snippet:flows#cond-grade}}

{{result:flows#cond-grade}}

### Named Branches

Give branches names for debugging or result identification:

{{snippet:flows#cond-named-branches}}

{{result:flows#cond-named-branches}}

### Complex Conditions

Any expression that returns a boolean works:

```hot
validate fn cond (user: Map): Map {
  is-null(user.email) => { err("Email required") }
  not(valid-email(user.email)) => { err("Invalid email") }
  lt(length(user.password), 8) => { err("Password too short") }
  => { user }
}
```

## Conditional-All Flow

Use `cond-all` when you want **all** matching branches to execute. Its
default branch (`=>`) is not a fallback: it always runs, alongside every
branch whose condition holds.

{{snippet:flows#cond-all-discounts}}

{{result:flows#cond-all-discounts}}

### Use Cases for cond-all

- Applying multiple rules/transformations
- Collecting all matching categories
- Running side effects for all matches
- Validation that collects all errors

{{snippet:flows#cond-all-validate}}

{{result:flows#cond-all-validate}}

## Match Flow

Use `match` to pattern match on types and literal values. The first matching pattern wins:

{{snippet:flows#match-direction-enum}}

```hot
describe fn match (dir: Direction): Str {
  Direction.Up => "Going up"
  Direction.Down => "Going down"
  Direction.Left => "Going left"
  Direction.Right => "Going right"
}

up Direction.Up
describe(up)  // → "Going up"
```

### Exhaustiveness

A `match` on a closed `enum` must cover every variant or include a `_` /
bare `=>` default arm. Missing variants produce **`non-exhaustive-match`**
at compile time. Union arms (`A | B`) count every variant they name toward
coverage, and an `Any` arm covers everything (it also satisfies the
open-enum default requirement below).

A `match` on a closed literal union (`Severity type "low" | "medium" |
"high"`, or an inline `"low" | "high"` parameter) follows the same rule:
every value needs an arm, or a default, `Any`, or type arm (`Str`) covers
the rest. The error lists the missing values. A nullable subject
(`Severity?`) also needs a `null` arm, and so does a nullable enum (`Dir?`).

A `match` on a named union of declared types (`Order type Draft | Paid`), or on
an inline one, needs an arm for each member, or a default.

The subject's type comes from a `fn match` parameter, a typed binding
(`s: Severity rate-of(x)`), or, for a `match` on a call (`match rate-of(x)
{ ... }`), the return type the called function declares.

Arms naming `Result` match the subject as a Result. A `Result` or `Result.Ok`
arm takes every `Ok`, so nothing else needs covering. A `Result.Err` arm
covers no value of the subject's type, so the other arms still must cover
each one. An `Err` matches no `Result.Ok` arm, so a `match` with a
`Result.Ok` arm and nothing for an `Err` (a `Result.Err`, `Result`, `Any` or
default arm) returns null for one, and `hot check` warns with
`unhandled-err`.

With no arm that names `Result`, a `match` consumes its subject as a parameter
does. An `Ok` is matched by the value it holds, so the arms need to cover only
that value, and an `Err` halts without reaching `_`. See
[Checking Results Explicitly](/docs/language/errors#checking-results-explicitly).

An arm naming a type the subject's values never have, such as `Circle =>` on a
`Shape` whose `Shape.Circle` variant holds a `Circle`, never matches: the
value is a `Shape.Circle`. `hot check` warns with `arm-never-matches`. Match the
variant, and bind its payload: `Shape.Circle (c) =>`. The same warning marks an
arm of a literal that a closed literal union doesn't have, such as a misspelled
`"hgih" =>` on a `Severity`, and an arm after one that already takes every
value it could match, such as `3 =>` after `Int =>`.

A `match` on an `open enum` MUST include a `_` / bare `=>` default arm,
because additional variants can be enrolled later via
`Source -> Enum.Variant` arrows. Missing the default produces
**`open-enum-match-missing-default`**.

```hot
Animal enum open { Dog, Cat }

label fn match (a: Animal): Str {
  Animal.Dog => { "dog" }
  Animal.Cat => { "cat" }
  _ => { "other" }              // required for open enums
}
```

### Value Matching

Match against literal values — `Int`, `Dec`, `Str`, `Bool`, `Null`, `Vec`, `Map`:

```hot
status-message fn match (code: Int): Str {
  200 => { "ok" }
  404 => { "not found" }
  500 => { "server error" }
  => { "unknown" }
}
```

### Mixed Type and Value Arms

Type and value arms can coexist. Arms are evaluated top-to-bottom; first match wins:

```hot
describe fn match (value: Any): Str {
  null => { "null" }
  0 => { "zero" }
  "" => { "empty string" }
  Int => { "integer" }
  Str => { "string" }
  => { "other" }
}
```

### Union Arms

Combine several patterns in one arm with `|` — the arm matches if **any**
atom matches. Atoms are the same pattern forms as single arms: types,
enum variants, literal values, and fully qualified type paths
(`::hot::type/Str`), mixed freely:

```hot
describe fn match (value: Any): Str {
  "" | Null => { "blank" }
  Int | Dec => { "number" }
  "yes" | "y" | true => { "affirmative" }
  => { "other" }
}
```

Enum variants union the same way, and union arms count toward
exhaustiveness — this match is exhaustive without a default arm:

```hot
Shape enum { Circle, Square, Triangle }

classify fn match (s: Shape): Str {
  Shape.Circle | Shape.Square => { "round-ish" }
  Shape.Triangle => { "pointy" }
}
```

Bindings receive the matched value as usual: `Str | Null (v) => { ... }`.

### Optional-Type Sugar

`T?` in a match arm means `T | Null`, exactly as in signatures:

```hot
greet fn (name: Str?): Str {
  match name {
    Str? => { `Hello, ${or(name, "stranger")}` }  // same as Str | Null
    _ => { "Hello, whatever you are" }
  }
}
```

### Union Subjects

When the matched name is typed as a union, `hot check` knows what it holds in
each arm. Inside a type arm the name has the type the arm names. In the
default arm it has the members that no earlier arm took:

```hot
describe fn (id: Int | Str | Null): Str {
  match id {
    Int => { `number ${add(id, 1)}` }   // id is an Int
    Null => { "none" }
    _ => { uppercase(id) }               // id is a Str
  }
}
```

This holds for built-in and declared types, at namespace level and inside
functions, and for the first parameter of a `fn match`. A value arm such as
`0 =>` takes one value, so the rest still includes its type. `match-all` runs
every matching arm, so its default arm keeps the declared type.

### The Any Pattern

`Any` is the top type: it matches every value. An `Any` arm acts like a
default arm (and satisfies exhaustiveness), but unlike `_` it can carry
a binding:

```hot
kind match value {
  Str => { "string" }
  Any (v) => { `something else: ${v}` }
}
```

### Expression Subjects

The match subject can be any expression — it is evaluated once:

```hot
result match length(name) {
  0 => { "empty" }
  5 => { "five chars" }
  => { "other" }
}
```

### Vec and Map Arms

Match collections by full structural equality:

```hot
result match coords {
  [0, 0] => { "origin" }
  [1, 0] => { "unit x" }
  => { "other" }
}
```

### Inline Match

Use `match` inline to branch on a value:

```hot
result get-result()

message match result {
  Result.Ok => `Success: ${result}`
  Result.Err => `Error: ${result}`
}
```

### Type-Level Matching

Match any variant of a type:

```hot
Shape enum { Circle(Dec), Square(Dec) }

// Matches any Shape variant
is-shape match value {
  Shape => true
  => false
}
```

A `Result` arm is different. It matches the subject as a Result, so it takes a
plain value as an `Ok`: `match 7 { Result => true  => false }` is `true`. To
test whether a value is a `Result`, use `is-result(value)`.

### Match Functions with Extra Arguments

Match flow functions can declare additional parameters after the parameter
whose argument is matched:

{{snippet:flows#match-direction-enum}}

{{snippet:flows#match-describe-direction}}

{{result:flows#match-describe-direction}}

## Match-All Flow

Use `match-all` when you want **all** matching patterns to execute:

{{snippet:flows#match-all-trait-enum}}

{{snippet:flows#match-all-describe-traits}}

{{result:flows#match-all-describe-traits}}

Results are keyed by the arm's pattern; a union arm produces a single
key joining its atoms (e.g. `"Int | Dec"`).

### Match Result Shape

Like other flows, match supports `All` annotations to collect branch results.
Use plain return types for single values and `All<Vec>` / `All<Map>` for
collected results.

Bare `All` is allowed only where the language already has a natural collect-all
default: `parallel`, `cond-all`, and `match-all`. On `serial`, `pipe`, `cond`,
and `match`, use explicit `All<Vec>` or `All<Map>` to make the collection shape
clear.

```hot
Trait enum { Flying, Swimming }

// match defaults to one winning result
// match-all defaults to All<Map> (keyed by branch)

// Get results as vector
traits: All<Vec> match-all creature {
  Trait.Flying => "flies"
  Trait.Swimming => "swims"
}
```

## Pipe Flow

The pipe `|>` chains transformations. The piped value becomes the **first argument** of the next function:

```hot
result 5 |> add(2) |> mul(3)
// 5 |> add(2) → add(5, 2) → 7
// 7 |> mul(3) → mul(7, 3) → 21
```

### Collection Pipelines

Pipes shine with collection operations:

```hot
// Using % placeholder lambdas for concise single-param operations
result [1, 2, 3, 4, 5]
  |> map(mul(%, 2))                    // [2, 4, 6, 8, 10]
  |> filter(gt(%, 5))                  // [6, 8, 10]
  |> reduce((a, x) { add(a, x) }, 0)  // 24 (multi-param: use explicit lambda)
```

### Pipes and `%` — How They Compose

Two rules govern how pipes and `%` interact:

1. **The pipe supplies the piped value as the first argument.** Don't add `%` for that — a pipe stage is already a partial call:

```hot
result 10
  |> mul(2)     // mul(10, 2) → 20
  |> add(5)     // add(20, 5) → 25
```

2. **`%` creates a lambda inside an argument supplied to a parameter whose type contains `Fn`** — such as the callback parameters of `map`, `filter`, `reduce`, and friends:

```hot
[1, 2, 3] |> map(mul(%, 2))    // % is each element → [2, 4, 6]
```

A bare `%` in a pipe stage with no enclosing argument supplied to a parameter
whose type contains `Fn` is a compile error:

<!-- hot-check: skip -->
```hot
doubled 10 |> mul(%, 2)
// error: Placeholder `%` in `doubled` (in `::myapp`) has no enclosing
// parameter slot of type `Fn` to bind to. Wrap the expression with
// `%(expr)` to construct an explicit lambda value, or move the `%` inside
// a higher-order function call.
```

The pipe already passes `10` as the first argument, so write `10 |> mul(2)`.

When you need a lambda where Hot wouldn't create one automatically, mark the boundary explicitly with `%(expr)` — see [Explicit Lambda Boundary](/docs/language/functions#explicit-lambda-boundary).

### Real-World Pipeline

```hot
process-users fn (users: Vec<Map>): Vec<Str> {
  users
    |> filter(%.active)
    |> map(%.email)
    |> filter(ends-with(%, "@company.com"))
    |> map(lowercase(%))
}
```

## Combining Flows

Use flows within function bodies:

{{snippet:flows#combining-flows}}

## Flow vs Function

Flows are expressions. Combining `fn` with a flow creates a callable function
whose body uses that flow's scheduling and result rules:

```hot
// Function with conditional flow
classify fn cond (x: Int): Str {
  lt(x, 0) => { "negative" }
  => { "positive" }
}

// Inline flow expression inside a function body
process fn (data: Map?): Map {
  result cond {
    is-null(data) => { err("No data") }
    => { data }
  }
  result
}
```

## Flow Result Shape

Flow result shape controls whether a flow returns its single produced value or
all produced values. Use a plain type annotation for the single value case and
`All<Vec>` / `All<Map>` when you want a collected result:

<!-- hot-check: assume ::api -->
```hot
// Single value (the default for serial, cond, match, and pipe)
result: Int serial {
  a 1
  b 2
}

// All values as a vector
values: All<Vec> serial {
  a 1
  b 2
}

// All values as a map keyed by branch or variable name
data: All<Map> parallel {
  user ::api/get-user(id)
  orders ::api/get-orders(id)
}

// Any other type opts a collect-all flow OUT of collection: the
// annotation states the type of the single final value. On
// single-value flows a plain annotation is an ordinary type check.
last: Int parallel {
  a 1
  b 2
}
```

Bare `All` is accepted only on natural collect-all flows (`parallel`,
`cond-all`, and `match-all`). Use `All<Vec>` or `All<Map>` on other flows.

A plain type annotation such as `Int` is not enforced at runtime, but
`hot check` reports an `annotation-mismatch` warning when an annotation names
a type the value can never be (for example `x: Int parallel { ... }` whose
final value is a `Str`). An annotation with a constraint is enforced: a
[`where` refinement](/docs/language/constraints) or a closed literal union
checks the flow's value at runtime, and a value that fails becomes
`Err(ConstraintError.Violation)`.

### Default Flow Shapes

Each flow type has a sensible default:

| Flow | Default | Behavior |
|------|---------|----------|
| `serial` | Single value | Returns the last expression's value |
| `parallel` | `All<Map>` | Returns all results as a map keyed by variable name |
| `cond` | Single value | Returns the matching branch's value |
| `cond-all` | `All<Map>` | Returns all matching results as a map keyed by branch name |
| `match` | Single value | Returns the matching arm's value |
| `match-all` | `All<Map>` | Returns all matching results as a map keyed by pattern |
| `\|>` (pipe) | Single value | Returns the final piped value |

### Explicit Result Shapes

Override the default when you need different results:

<!-- hot-check: assume ::api -->
```hot
// Parallel defaults to All<Map>
data parallel {
  user ::api/get-user(id)
  orders ::api/get-orders(id)
  prefs ::api/get-prefs(id)
}
// => {user: ..., orders: ..., prefs: ...}

// Bare All is accepted on collect-all flows and keeps the natural map shape
data: All parallel {
  user ::api/get-user(id)
  orders ::api/get-orders(id)
}
// => {user: ..., orders: ...}

// Parallel with All<Vec> - get results as a vector
values: All<Vec> parallel {
  a fetch-a()
  b fetch-b()
  c fetch-c()
}
// => [<a-result>, <b-result>, <c-result>]

// cond-all defaults to All<Map>
results cond-all {
  check-a() => a { "A passed" }
  check-b() => b { "B passed" }
  check-c() => c { "C passed" }
}
// => {a: "A passed", c: "C passed"} (if A and C pass)

// cond-all with All<Vec> - collect as vector (no branch names)
discounts: All<Vec> cond-all {
  is-member => { "10% off" }
  gt(total, 100) => { "Free shipping" }
  has-coupon => { "Coupon applied" }
}
// => ["10% off", "Free shipping"] (if member with $150 order, no coupon)

// Pipe with All<Vec> - collect all intermediate values
steps: All<Vec> 5 |> add(2) |> mul(3)
// => [5, 7, 21]

// Pipe with All<Map> - stages are keyed by position, starting with the input
staged: All<Map> 5 |> add(2) |> mul(3)
// => {pipe_0: 5, pipe_1: 7, pipe_2: 21}
```

Parallel scheduling is defined by named bindings and their dependencies.
Standalone, unbound expressions do not become collected result slots; bind
every concurrent operation even when using `All<Vec>`. A `fn parallel`
definition can collect unbound body expressions into an explicit `All<Vec>`,
but named bindings work consistently in both forms. Branches complete
independently, so an `Err` remains in its branch's slot rather than cancelling
siblings. It propagates when ordinary code later consumes that result.

Because branches are independent slots, a deep-path assignment into an
existing binding (`st.a.b 99`) is rejected at compile time inside `parallel` —
both the standalone block and `fn parallel` forms: concurrent writes into a
shared root have no defined order. Bind a new name in the branch and merge
after the flow, or use a serial flow. The check does not look inside nested
flows: a `serial { }` block nested in a parallel branch can still write to an
outer binding, but its merge order across branches is undefined — treat that
pattern as unsupported.

### Function Result Shapes

A function's return annotation shapes its body. In a flow function
(`fn parallel`, `fn cond-all`, `fn serial`, and so on) the body is that flow.
A plain `fn` body in braces is a serial flow, so `All<Vec>` or `All<Map>`
collects its bindings:

```hot
measure fn (xs: Vec<Int>): All<Map> {
  count length(xs)
  total reduce(xs, add(%1, %2), 0)
}
// measure([1, 2, 3]) => {count: 3, total: 6}
```

When a plain `fn` body is a single flow expression, such as a pipe or a
`cond-all` block, an `All` annotation shapes that flow instead, as it does on
a binding of the same expression:

```hot
trace fn (x: Int): All<Vec> { x |> add(2) |> mul(3) }
// trace(5) => [5, 7, 21], like `steps: All<Vec> 5 |> add(2) |> mul(3)`
```

A collecting flow holds only the bindings made in its own body. A function or
lambda called inside it binds its parameters and locals in its own frame, so
they never appear in the caller's collected result. Neither do the bindings of
a nested block:

```hot
sizes fn (): All<Map> {
  a {
    t 1
    add(t, 1)
  }
  b 5
}
// sizes() => {a: 2, b: 5}
```

## Summary

| Flow | Use When |
|------|----------|
| `serial` | Sequential execution (default) |
| `parallel` | Concurrent execution with automatic dependency resolution |
| `cond` | Choose one branch based on conditions |
| `cond-all` | Execute all matching branches |
| `match` | Pattern match on types and values |
| `match-all` | Execute all matching type/value patterns |
| `\|>` | Chain transformations on data |

Flows make Hot's scheduling and result behavior explicit. You always know
whether operations run in sequence, parallel, or conditionally.
