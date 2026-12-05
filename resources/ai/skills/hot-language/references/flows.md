# Hot Flows Reference

Flows are expressions that define execution and result-collection patterns.
They can be used inline or combined with `fn` to define a function whose body
uses that flow.

## Flow Types

| Flow | Behavior | Default Return |
|------|----------|----------------|
| `serial` | Sequential execution | Last value |
| `cond` | First matching branch | Matched value |
| `cond-all` | ALL matching branches | Map of results |
| `match` | Pattern match, first | Matched value |
| `match-all` | Pattern match, all | Map of results |
| `parallel` | Concurrent execution | Map of results |

## Serial Flow

Sequential execution, returns last value. This is the implicit default for function bodies.

```hot
// Explicit serial flow
process fn serial (data: Map): Map {
    validated validate(data)
    enriched enrich(validated)
    save(enriched)  // Returns this
}

// Implicit (same behavior)
process fn (data: Map): Map {
    validated validate(data)
    enriched enrich(validated)
    save(enriched)
}
```

## if() vs cond

Hot provides two ways to handle conditionals:

**`if(condition, then, else)`** — Use for simple binary conditions:
```hot
status if(gt(count, 0), "positive", "non-positive")
```

**`cond` flow** — Use for multiple conditions or complex branching:
```hot
status cond {
    lt(count, 0) => { "negative" }
    eq(count, 0) => { "zero" }
    => { "positive" }
}
```

The `if()` function uses lazy arguments, so only the matching branch is evaluated. For more than two branches, use `cond`.

## Cond Flow

Conditional branching. Evaluates conditions top-to-bottom, executes first matching branch.

### As Function Definition

```hot
classify fn cond (x: Int): Str {
    lt(x, 0) => { "negative" }
    eq(x, 0) => { "zero" }
    => { "positive" }  // Default case (no condition)
}
```

### As Standalone Expression

```hot
process fn (order: Map): Str {
    // Standalone cond within a function body (errors propagate automatically)
    status cond {
        is-empty(order.items) => { err("No items") }
        lt(order.total, 0) => { err("Invalid total") }
        => { "valid" }
    }

    // Continue with status...
    status
}
```

### Branch Syntax

<!-- hot-check: skip -->
```hot
condition => { result }     // With condition
=> { result }               // Default (always matches)
_ => { result }             // Also valid as default (Rust-style wildcard)
```

`cond` conditions use Hot truthiness: `false`, `null`, and `Err` results are
falsy. Everything else — including `0`, `""`, `[]`, and `{}` — is truthy. An
`Ok(x)` is truthy iff `x` is truthy. This lets you fall through on missing or
failed values:

```hot
display-name cond {
    user.nickname => { user.nickname }     // skipped if null; "" still matches
    user.name => { user.name }
    => { "Anonymous" }
}
```

`cond` does not bind the condition's value. To act on a Result without
auto-unwrapping it, bind first and then check with `is-ok`/`is-err`:

```hot
config fetch-config()
result cond {
    is-ok(config) => { use-config(config) }
    => { use-defaults() }
}
```

When you specifically need to handle empty strings or empty collections, use
`is-empty(...)` rather than relying on truthiness.

## Cond-All Flow

Executes ALL branches whose conditions are true. Returns a Map keyed by branch names.

```hot
process fn (order: Map): Map {
    // All matching branches execute
    effects cond-all {
        order.is-gift => gift { add-gift-wrap(order) }
        order.priority => priority { flag-priority(order) }
        order.notify => notify { send-notification(order) }
        => standard { log-order(order) }
    }
    // Returns: {gift: ..., priority: ..., notify: ..., standard: ...}
    // Only keys for branches that matched
}
```

**Branch names are required** in `cond-all` to key the result map:

<!-- hot-check: skip -->
```hot
condition => name { result }
=> default-name { result }
```

## Match Flow

Pattern matching on types, enum variants, and literal values. First matching arm wins.

### Type/Variant Arms

```hot
describe fn match (shape: Shape): Str {
    Shape.Circle => { `Circle with radius ${shape.radius}` }
    Shape.Rectangle => { `Rectangle ${shape.width}x${shape.height}` }
    Shape.Point => { "A point" }
}
```

`match` functions may declare additional parameters after the parameter whose
argument is matched:

```hot
render fn match (shape: Shape, color: Str): Str {
    Shape.Circle => { `${color} circle ${shape.radius}` }
    Shape.Rectangle => { `${color} rectangle ${shape.width}x${shape.height}` }
}
```

### Matching a Variant's Payload

Inside an `Enum.Variant` arm, a binding the arm names (`Reply.Declined (why)`)
holds that variant's payload: a `Vec`, a `Str`, an `Int`, and so on. The
matched name, including a `fn match` parameter, keeps the variant, so an arm
can pass it on as the enum. A record payload's fields read through the matched
name, as `shape.radius` does above. A union arm (`Reply.Steps | Reply.Declined
=>`) and a type-level arm (`Reply =>`) keep the whole variant.

```hot
Reply enum { Steps(Vec), Declined(Str), Pending }

summarize fn match (r: Reply): Str {
    Reply.Steps (steps) => { `${length(steps)} steps` }  // steps is the Vec
    Reply.Declined (why) => { `declined: ${why}` }      // why is the Str
    Reply.Pending => { "pending" }
}

// Without a binding, the matched name is the variant: pass it on as the enum
keep-declined fn match (r: Reply): Reply {
    Reply.Declined => { r }
    _ => { Reply.Pending }
}
```

Don't use the matched name as the payload: `length(r)` counts the variant's own
keys and `${r}` shows the variant, not its text. `hot check` warns with
`variant-as-payload` when the name reaches a place that takes the payload's type
but not the variant, such as an argument or a declared return type. Bind the
payload in the arm instead.

A variant that holds a record reads as that record. With `Status enum {
Open(Ask) }`, a parameter, return type or annotated binding that declares `Ask`
takes a `Status.Open` as it is: constraints checked, still the variant.
`Ask(status)` and a record field (`Holder(ask: status)`) build the `Ask`
itself. `is-type`, `match` arms and overload dispatch stay exact.

### Exhaustiveness

A `match` on a closed `enum` must cover every variant or include a `_` /
bare `=>` default arm. Union arms (`A | B`) count every variant they name
toward coverage, and an `Any` arm covers everything (it also satisfies
the open-enum default requirement below). Missing variants produce
**`non-exhaustive-match`** at compile time.

A `match` on a closed literal union (`Severity type "low" | "medium" |
"high"`, or an inline `"low" | "high"` parameter) follows the same rule:
every value needs an arm, or a default, `Any`, or type arm (`Str`) covers
the rest, and the error lists the missing values. A nullable subject
(`Severity?`) also needs a `null` arm.

A `match` on an `open enum` MUST include a `_` / bare `=>` default arm,
because new variants can be enrolled at any time via arrows. Missing the
default produces **`open-enum-match-missing-default`**.

```hot
Animal enum open { Dog, Cat }

label fn match (a: Animal): Str {
    Animal.Dog => { "dog" }
    Animal.Cat => { "cat" }
    _ => { "other" }              // required for open enums
}
```

An **open literal union** (`type open "a" | "b"`) is not checked for
exhaustiveness: other declarations can add members, so `hot check` accepts
a `match` on one with no default arm, and a value that no arm matches makes
the `match` return `null`. Nothing reports the missing default, so add a
`_` / bare `=>` default arm yourself whenever a value can fall outside your
arms. The bare `=>` form reads naturally for catch-all fallbacks in
dispatch helpers; `::hot::media/is-image` is a canonical example, where an
open `Media` alias is matched and unknown subtypes fall through to the
default arm.

### Value Arms

Match against literal values: `Int`, `Dec`, `Str`, `Bool`, `Null`, `Vec`, `Map`. Uses exact equality.

```hot
status-message fn match (code: Int): Str {
    200 => { "ok" }
    404 => { "not found" }
    500 => { "server error" }
    _ => { "unknown" }  // bare => also works as default
}
```

### Mixed Arms

Type and value arms can coexist. Evaluated top-to-bottom; first match wins.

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

Combine patterns in one arm with `|` — the arm matches if any atom
matches. Atoms are the same forms as single arms (types, enum variants,
literals, `::ns/Type` paths) and mix freely. Bindings work as usual.

```hot
describe fn match (value: Any): Str {
    "" | Null => { "blank" }
    Int | Dec => { "number" }
    "yes" | "y" | true => { "affirmative" }
    => { "other" }
}

classify fn match (s: Shape): Str {
    Shape.Circle | Shape.Rectangle => { "has area" }
    Shape.Point => { "no area" }       // exhaustive: unions count variants
}
```

### Optional and Any Patterns

`T?` in a match arm is sugar for `T | Null`, exactly as in signatures.
`Any` is the top type — it matches every value and satisfies
exhaustiveness like a default arm, but unlike `_` it can carry a
binding.

```hot
kind match x {
    Str? => { "text or null" }         // same as Str | Null
    Any (v) => { `something else: ${v}` }
}
```

### Expression Subjects

The match subject can be any expression — it is evaluated once.

```hot
result match length(name) {
    0 => { "empty" }
    5 => { "five chars" }
    => { "other" }
}

result match response.status {
    200 => { "ok" }
    404 => { "not found" }
    => { `error: ${response.status}` }
}
```

### Vec and Map Arms

Match collections by full structural equality. Partial matching is not supported.

```hot
result match coords {
    [0, 0] => { "origin" }
    [1, 0] => { "unit x" }
    => { "other" }
}

result match config {
    {mode: "debug"} => { "debug mode" }
    {mode: "release"} => { "release mode" }
    => { "unknown mode" }
}
```

### As Standalone Expression

```hot
process fn (result: Result): Str {
    message match result {
        Result.Ok => { `Success: ${result}` }
        Result.Err => { `Error: ${result}` }
        _ => { `Unknown: ${result}` }
    }
    message
}
```

### Accessing Matched Values

After matching, access the value directly through the matched variable:

```hot
Click type { x: Int, y: Int, target: Str }
KeyPress type { key: Str }
Event enum { Click(Click), KeyPress(KeyPress) }
Action enum { Navigate(Str), Input(Str) }

handle fn (event: Event): Action {
    action match event {
        Event.Click => {
            println(`Clicked at ${event.x}, ${event.y}`)
            Action.Navigate(event.target)
        }
        Event.KeyPress => {
            Action.Input(event.key)
        }
    }
    action
}
```

## Match-All Flow

Pattern matching where ALL matching arms execute. Returns Map keyed by the arm's pattern.

Each key is the arm's pattern as written, as a string. For type arms, the key is the type string (e.g., `"Int"`, `"Shape.Circle"`). For value arms, the key is the pattern's source text, not the value: a `200` arm's key is `"200"`, and a `"hello"` arm's key is `"\"hello\""`, quotes included. So `get(results, 200)` and `get(results, "hello")` return `null`. A union arm produces a single key joining its atoms (e.g., `"Int | Dec"`).

```hot
Trait enum { Flying, Swimming, Walking }

describe fn match-all (creature: Trait): All<Map> {
    Trait.Flying => { "can fly" }
    Trait.Swimming => { "can swim" }
    Trait.Walking => { "can walk" }
}
// describe(Trait.Flying) returns {"Trait.Flying": "can fly"}
```

### Match-All with Mixed Arms

```hot
x 200
results match-all x {
    200 => { "is 200" }
    Int => { "is integer" }
}
// results: {"200": "is 200", "Int": "is integer"}
// get(results, "200") is "is 200"; get(results, 200) is null
```

## Parallel Flow

Requests dependency-aware concurrency. Independent bindings execute
concurrently, while bindings that reference earlier results wait for them.
Parallelism is explicit: ordinary serial code is never parallelized
automatically. The default result is a Map keyed by variable names.

### As Function Definition

```hot
fetch-user-data fn parallel (id: Str): All<Map> {
    profile ::http/get(`/users/${id}`)
    posts ::http/get(`/users/${id}/posts`)
    friends ::http/get(`/users/${id}/friends`)
}
// Returns: {profile: ..., posts: ..., friends: ...}
```

Parallel flow respects dependencies. Independent bindings run concurrently, but
a binding that references an earlier value waits for that value:

```hot
enrich-user fn parallel (id: Str): All<Map> {
    user fetch-user(id)
    orders fetch-orders(user.id)
    prefs fetch-preferences(user.id)
    summary build-summary(orders, prefs)
}
```

Dependency analysis follows references between Hot bindings. It cannot detect
conflicts in external state such as two branches writing the same database row
or file. If a branch fails, sibling effects that already started cannot be
rolled back automatically.

### As Standalone Expression

```hot
process fn (userId: Str): Map {
    // Parallel fetch within sequential function
    data parallel {
        user fetch-user(userId)
        permissions fetch-permissions(userId)
        preferences fetch-preferences(userId)
    }

    // data is {user: ..., permissions: ..., preferences: ...}
    process-user(data)
}
```

### Error Handling in Parallel

Parallel branches run independently. An `Err` produced by one branch remains
in that branch's result slot; it does not cancel sibling branches. Consuming
that result later still propagates the error normally:

```hot
fetch-all fn parallel (ids: Vec<Str>): All<Map> {
    a fetch(ids[0])  // An Err remains in a
    b fetch(ids[1])
    c fetch(ids[2])
}
```

## Flow Result Shape

Use `All<Vec>` or `All<Map>` annotations to collect all flow results.
Bare `All` is allowed only on natural collect-all forms (`parallel`,
`cond-all`, and `match-all`); use explicit `All<Vec>` or `All<Map>` on
`serial`, `pipe`, `cond`, and `match`.

A plain annotation on a natural collect-all flow is not documentation for its
usual Map result: it opts the flow out of collection and describes one final
value. Use `All<Map>` when the collected Map is part of the contract.

| Shape | Behavior |
|-------|----------|
| Plain/no annotation | Return single value (default for serial, cond, match) |
| `All<Vec>` | Return results as vector |
| `All<Map>` | Return results as map (default for parallel, cond-all, match-all) |
| Any other type | On a collect-all flow: return only the single final value (`x: Int parallel { ... }`) |

```hot
// Return parallel results as a vector instead of a map
results: All<Vec> parallel {
    a fetch-a()
    b fetch-b()
    c fetch-c()
}
// Returns: [result-a, result-b, result-c]

// Explicit map shape for named parallel work
result: All<Map> parallel {
    a fetch-a()
    b fetch-b()
}
// Returns: {a: result-a, b: result-b}
```

`parallel` schedules named bindings and their dependency graph. Standalone,
unbound expressions are not collected as result slots, so give every concurrent
operation a binding even when the requested output shape is `All<Vec>`. The
function-definition form (`fn parallel ...`) can collect its unbound body
expressions into an explicit `All<Vec>`, but named bindings remain the clearest
and most portable form between standalone and function flows. Deep-path
assignment into an existing binding (`st.a.b 99`) is a compile-time error
inside `parallel` (standalone blocks and `fn parallel` bodies alike) —
concurrent writes into a shared root have no defined order; bind a new name
and merge after the flow. The check does not look inside nested flows: never
deep-assign to an outer binding from a `serial { }` block nested in a parallel
branch — its merge order is undefined.

## Nested Flows

Flows can be nested within each other:

```hot
process fn (request: Request): Response {
    // Outer: parallel for concurrent fetches
    data parallel {
        user fetch-user(request.user-id)
        config fetch-config()
    }

    // Inner: cond for validation
    validated cond {
        is-null(data.user) => { err("User not found") }
        not(data.config.enabled) => { err("Service disabled") }
        => { ok(data) }
    }

    // Inner: match for result handling
    response match validated {
        Result.Ok => { Response.success(validated) }
        Result.Err => { Response.error(validated) }
        _ => { Response.error(validated) }
    }

    response
}
```

## Common Patterns

### Early Return with Cond

```hot
validate fn cond (input: Map): Map {
    is-empty(input.name) => { err("Name required") }
    lt(length(input.name), 2) => { err("Name too short") }
    is-empty(input.email) => { err("Email required") }
    not(contains(input.email, "@")) => { err("Invalid email") }
    => { input }
}
```

### Parallel with Fallback

```hot
fetch-with-fallback fn (id: Str): Data {
    results parallel {
        primary fetch-primary(id)
        backup fetch-backup(id)
    }

    if(is-ok(results.primary), results.primary, results.backup)
}
```

### Match with Exhaustive Patterns

```hot
Direction enum { Up, Down, Left, Right }

move fn match (dir: Direction, pos: Point): Point {
    Direction.Up => { Point({x: pos.x, y: sub(pos.y, 1)}) }
    Direction.Down => { Point({x: pos.x, y: add(pos.y, 1)}) }
    Direction.Left => { Point({x: sub(pos.x, 1), y: pos.y}) }
    Direction.Right => { Point({x: add(pos.x, 1), y: pos.y}) }
}
```
