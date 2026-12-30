---
name: hot-language
description: >
  Write code in the Hot programming language. Use when creating, editing,
  or reviewing .hot files. Hot is an expression-oriented functional workflow
  language with gradual typing, dependency-aware parallel flows, no arithmetic
  or comparison infix operators, and binding syntax without `=`. IMPORTANT:
  Hot syntax and execution semantics differ significantly from conventional
  languages - always check these references before writing Hot code.
metadata:
  author: hotdev
  version: "1.9.0"
  license: Apache-2.0
---

# Hot Language Skill

Hot is an expression-oriented functional language for backend workflows.
Ordinary function arguments are eager and ordinary function bodies are serial;
an explicit `parallel` flow automatically schedules independent bindings by
dependency. Types are gradual: known records are checked structurally, while
constructed types and enum variants retain nominal runtime tags. This skill
provides detailed reference documentation for the Hot programming language.

> **Note**: For quick syntax rules, see AGENTS.md in the project root. This skill contains extended reference documentation.

## Critical Syntax Rules

**These are non-negotiable - violating them causes parse errors or silently
wrong code:**

| ❌ Wrong | ✅ Correct | Rule |
|----------|-----------|------|
| `name = "Alice"` | `name "Alice"` | No `=` for assignment |
| `a + b` | `add(a, b)` | No infix operators |
| `a == b` | `eq(a, b)` | Comparison is a function |
| `if (x) { } else { }` | `if(x, then, else)` or `cond` flow | No if/else blocks: `if` is a function, and `if (x) {` binds a variable named `if` |
| `for x in items` | `map(items, ...)` or `for-each(iter, ...)` | No loops |
| `items.0` | `items[0]` | Use brackets for array indexing |
| `items[add(i, 1)]` | `get(items, add(i, 1))` | Brackets take only a name or a literal |
| `div(7, 2)` for `3` | `Int(div(7, 2))` | `div` keeps the fraction: `div(7, 2)` is `3.5` |
| `add (1, 2)` | `add(1, 2)` | A space before `(` never calls: `add (1, 2)` binds a variable named `add` |
| `{x}` for a map | `{x,}` or `{x: x}` | Single-key punning needs comma |
| `map(gs, filter(%, gt(%, 0)))` | `map(gs, filter(%, (n) { gt(n, 0) }))` | No nested implicit `%` lambdas (`nested-placeholder`) |
| `(a, b)` then `{` on the next line | `(a, b) {` | A lambda's `{` goes on the line of its `)` |
| `(acc, _) { ... }` | `(acc, n) { ... }` | `_` can't name a parameter: name it, even if unused |
| `f fn (a) { ... }` twice, for two versions | `f fn (a) { ... }` then `fn (a, b) { ... }` | Write the name once, and a `fn` for each version |

`hot check` warns (`binding-shadows-function`) when a spaced-paren binding
shadows a function, and `hot test` warns about a test with no assertions.
Parameter lists can span lines, in named functions and lambdas: put one or
more parameters per line, then `): Ret {` on the closing line. A named
function's `{` may also start the next line; a lambda's may not.

## Semantic Rules Agents Must Preserve

- A **parameter** is a named input declared by a function; an **argument** is
  an expression supplied in a call. In `greet fn (name: Str): Str { name }`,
  `name` is a parameter; in `greet("Alice")`, `"Alice"` is an argument.
- Ordinary function arguments are eager, and ordinary function bodies are
  serial. Never imply that Hot parallelizes arbitrary code.
- Use `parallel` intentionally, usually for independent I/O. Hot analyzes
  dependencies between bindings inside that flow; it cannot detect conflicts
  in shared external state.
- `parallel`, `cond-all`, and `match-all` naturally collect results. Use
  `All<Map>` or `All<Vec>` to declare collection explicitly. A plain annotation
  on one of these flows opts out of collection and describes one final value.
- Function return annotations name the successful value, not a visible
  `Result` wrapper. Do not add `ok(...)` around every successful return.
- Binding a `Result` preserves it. Ordinary consumption unwraps `Ok` or
  propagates `Err`. A parameter declared `Result` (as in `is-err`) receives the
  intact Result, however the function is called; `match` selects by variant and
  exposes its payload inside the selected arm. Result checks never catch a
  halt (`fail()`, `cancel()`, a consumed `Err`), and `lazy` only defers
  evaluation.
- Records are structurally compatible where their fields are known. Custom
  types and enum variants also carry nominal tags used for matching and
  dispatch.
- Values have immutable semantics. Reusing a name or assigning a deep path
  creates an updated binding rather than mutating a shared object.
- A parameter marked `lazy` holds its argument expression as a non-memoized
  deferred computation. Bind `do value` before reusing it if evaluating it
  may be expensive or effectful.
- Prefer `map`, `filter`, `reduce`, iterators, and `for-each` for iteration.
  Recursion is stack-safe only when a function calls itself in tail position.
  Any other recursion, including two functions that call each other, fails at
  a depth of 4,096. See [Loops](#loops).
- Closed literal unions are enforced at runtime at every boundary
  (parameters, typed fields, constructors, returns, updates). A value outside
  the union is `Err(ConstraintError.Violation)`. Declare a union `open` when
  its values come from outside your code, such as API responses or JSON.
- `where` predicates run at namespace scope: they can use top-level values
  and functions, but not parameters or locals. `where` is reserved and can't
  name a binding or function.

## File Structure

Every Hot file must start with a namespace declaration:

```hot
::myapp::users ns

// Namespace aliasing: create short aliases
::http ::hot::http
::env ::hot::env

// Import specific items
HttpResponse ::hot::http/HttpResponse

// Variables (no = sign)
api-url ::env/get("API_URL", "https://api.example.com")
max-retries: Int 3

// Functions (return type is the success type, not Result)
get-user fn (id: Str): Map {
    response ::http/get(`${api-url}/users/${id}`)
    // A 404 or 500 is still a response: check the status, not just is-ok.
    if(::http/is-ok-response(response), response.body, err("Failed"))  // no ok() needed
}
```

## Quick Reference

### Variables

```hot
name "Alice"              // Inferred type
count: Int 42             // Explicit type
config {key: "value"}     // Map literal
query """                 // Block string (indent-aware, no interpolation)
    SELECT * FROM users
    WHERE active = true
    """
tpl ```                   // Block template string (indent-aware + interpolation)
    SELECT * FROM ${table}
    WHERE id = ${id}
    ```
```

### Deep Paths

```hot
user.name "Alice"
user.settings.theme "dark"
servers[0] "api.example.com"
items[] "first"           // append to vector
shopping.items[] "apple"  // append to nested vector
```

### Functions

```hot
// Basic function
greet fn (name: Str): Str {
    `Hello, ${name}!`
}

// Conditional flow function
classify fn cond (x: Int): Str {
    lt(x, 0) => { "negative" }
    eq(x, 0) => { "zero" }
    => { "positive" }  // Default case
}

// Parallel execution function
fetch-all fn parallel (id: Str): All<Map> {
    user ::http/get(`/users/${id}`)
    posts ::http/get(`/users/${id}/posts`)
}
```

Each `fn` after a name adds a version of the function. The same goes for the
constructors of a type:

```hot
scaled
fn (n: Int): Int { scaled(n, 10) }
fn (n: Int, by: Int): Int { mul(n, by) }
```

Hot 3.0.34 and older drop a second `fn` without a word. For them, write one
`fn` and commas between the versions: `scaled fn (n) { ... }, (n, by) { ... }`.

### Loops

Hot has no loop statement. For a known number of steps, `reduce` over a
`range` and keep what changes in the accumulator, as a Map if it is several
values:

```hot
factorial fn (n: Int): Int {
    reduce(range(1, add(n, 1)), (acc, i) { mul(acc, i) }, 1)
}

fibonacci fn (n: Int): Int {
    pair reduce(range(0, n), (p, i) { {a: p.b, b: add(p.a, p.b)} }, {a: 0, b: 1})
    pair.a
}
```

To stop on a condition, write a function that calls itself, with the state as
its parameters. The call must be the whole result of its branch, which makes
it run in constant stack space:

```hot
collatz-steps fn cond (n: Int, steps: Int): Int {
    eq(n, 1) => { steps }
    eq(mod(n, 2), 0) => { collatz-steps(Int(div(n, 2)), add(steps, 1)) }
    => { collatz-steps(add(mul(n, 3), 1), add(steps, 1)) }
}

steps collatz-steps(27, 0)  // 111
```

### Flows

Flows are expressions. Combining `fn` with a flow defines a function whose body
uses that execution model.

- `serial` - Sequential execution (default)
- `cond` - First matching branch wins
- `cond-all` - ALL matching branches execute, returns Map
- `match` - Pattern match on types/values, first match wins; arms support unions (`A | B`), `T?` sugar for `T | Null`, and `Any` (matches everything)
- `match-all` - Pattern match, ALL matches execute
- `parallel` - Dependency-aware concurrent execution, returns Map

```hot
process fn (data: Map): Map {
    // Inline cond flow (errors propagate automatically)
    validated cond {
        is-empty(data) => { err("Empty") }
        => { data }
    }

    // Parallel flow
    results parallel {
        a fetch-a(validated)
        b fetch-b(validated)
    }

    results
}
```

### Types

```hot
// Struct type: construct by naming the fields, or from one Map
User type { id: Str, email: Str, active: Bool }
user User(id: "1", email: "a@b.com", active: true)
user User({id: "1", email: "a@b.com", active: true})

// Enum type — `match` must cover every variant or use a `_` default arm
Direction enum { Up, Down, Left, Right }
dir Direction.Up

// Enum with data
Shape enum { Circle(Circle), Point }

// Open enum — extensible via `Source -> Enum.Variant` arrows.
// Match on an open enum REQUIRES a `_` default arm.
Animal enum open { Dog, Cat }
Bird type { species: Str }
Bird -> Animal.Bird               // bodyless arrow enrolls the variant

// Literal union (enum-like, raw values). Closed unions reject other values
// at runtime; `open` unions accept them.
Fruit type "apple" | "banana" | "orange"

// Constraints: a failing value is Err(ConstraintError.Violation)
Port type Int where between(%, 1, 65535)
listen fn (port: Port): Str { `listening on ${port}` }
withdraw fn (amount: Int, balance: Int) where lte(%.amount, %.balance): Int {
    sub(balance, amount)
}

// Open literal union — extensible by re-declaring at top level.
// Leading `|` makes single-member extensions read naturally.
HttpMethod type open "GET" | "POST" | "PUT" | "DELETE" | "PATCH"
HttpMethod type open | "CONNECT"
HttpMethod type open | "TRACE"

// Type coercion
Date -> Str fn (d: Date): Str { `${d.year}-${d.month}-${d.day}` }
```

### Common Functions

- **Math**: `add`, `sub`, `mul`, `div`, `mod`, `abs`, `round`
- **Comparison**: `eq`, `ne`, `lt`, `gt`, `lte`, `gte`
- **Logic**: `and`, `or`, `not`, `if`
- **Collections**: `map`, `filter`, `reduce`, `first`, `rest`, `concat`, `length`, `get`
- **Strings**: `uppercase`, `lowercase`, `trim`, `split`, `join`
- **Results**: `ok`, `err`, `is-ok`, `is-err`

### Pipe Operator

Piped value becomes the **first** argument:

```hot
result 5 |> add(2) |> mul(3)  // add(5,2)=7, mul(7,3)=21
```

### App and Platform Patterns

```hot
HttpRequest ::hot::http/HttpRequest
HttpResponse ::hot::http/HttpResponse

// Function aliases can carry metadata and point at another function.
// Define the function first: an alias is a namespace value, and a
// namespace value can't refer to a definition later in the file.
handle-signup fn (request: HttpRequest): HttpResponse {
    HttpResponse({status: 200, body: {ok: true}})
}

signup-webhook
meta {webhook: {service: "leads", path: "/signup"}}
handle-signup

// Use HttpRequest for headers/raw body; simple get/post helpers have fixed arity.
response ::hot::http/request(HttpRequest({
    method: "POST",
    url: "https://api.example.com/users",
    headers: {Authorization: `Bearer ${api-key}`},
    body: untype(user),
}))
```

## Event Handlers and Schedules

```hot
// Event handler: `event` is an `Event`, {type, data}
on-user-created meta {on-event: "user:created"}
fn (event: Event) { send-email(event.data.email) }

// With retry
on-payment meta {on-event: "payment:received", retry: 3}
fn (event) { process(event.data) }

// Scheduled function
daily-sync meta {schedule: "0 2 * * *", retry: {attempts: 5, delay: 10000}}
fn (event) { sync-data() }
```

A handler works the same with or without a named workflow. When several
handlers form one process, a name is worth adding: the Hot App then shows them
together under it, instead of under "Unnamed Workflows". A lone handler doesn't
need one.

```hot
Onboarding
meta {doc: "Welcomes new users.", workflow: {name: "Onboarding", tags: ["users"]}}
type {}

on-signup meta {on-event: "user:signup", workflows: [Onboarding]}
fn (event: Event) { send("user:created", event.data) }
```

See [Named Workflows](references/meta.md#named-workflows) for which sends the
workflow graph finds on its own.

## Testing

```hot
test-add meta ["test"]
fn () {
    assert(eq(add(1, 2), 3), "1 + 2 should equal 3")
}
```

Run tests with `hot test`.

## Reference Documentation

This skill includes detailed reference files:

| File | Description |
|------|-------------|
| [references/syntax.md](references/syntax.md) | Complete syntax reference |
| [references/hot-std.md](references/hot-std.md) | Full standard library documentation |
| [references/flows.md](references/flows.md) | Flow patterns, `if()` vs `cond`, flow result shapes |
| [references/types.md](references/types.md) | Type system, type coercion |
| [references/error-handling.md](references/error-handling.md) | Auto-unwrapping, `Result` parameters, lazy arguments, Result patterns |
| [references/sequences.md](references/sequences.md) | Eager collections, lazy iterators, the `Next` type |
| [references/meta.md](references/meta.md) | Metadata for tests, events, schedules, MCP tools, webhooks, and context |

## Code Examples

See the [examples/](examples/) directory for working Hot code:
- `basic.hot` - Variables, functions, conditionals, pipes
- `types-and-enums.hot` - Custom types, enums (closed + open), literal unions (closed + open), arrow enrollment, exhaustive match, type coercion
- `flows.hot` - Parallel, cond-all, match-all, flow result shapes
- `error-handling.hot` - Auto-unwrapping, `Result` parameters, lazy arguments, Result patterns
- `sequences.hot` - Eager collections, lazy iterators, range functions
- `event-handlers.hot` - Events, schedules, retry patterns
- `http-service.hot` - HTTP requests, API integration
- `webhooks.hot` - Inbound webhooks, function aliases, and `HttpResponse`
- `stores.hot` - Persistent stores, list entry shape, and semantic search setup

## CLI Commands

```bash
hot dev             # Start dev server (watches for changes)
hot run file.hot    # Run a Hot file
hot check           # Type check the project
hot check file.hot  # Type check one file
hot test            # Run tests
hot repl            # Interactive REPL
hot deploy          # Deploy to Hot cloud
```

Run `hot check` before you call a program finished. `hot fmt --check` looks at
layout only: it passes a file that calls a function that doesn't exist.

### Input and Output of `hot run`

`hot run` takes a file and no arguments for the program. Pass input another
way:

- **An environment variable:** `WHO=Ada hot run hello.hot`, read with
  `::hot::env/get("WHO", "nobody")`.
- **A context variable:** `hot run hello.hot --ctx my.ctx.hot`, read with
  `::hot::ctx/get("who")`. The file is Hot code that calls
  `::hot::ctx/set({who: "Ada"})`. Use this for secrets.
- **A file or standard input, outside a project only:**
  `read-file("input.txt")` reads from the current directory, and
  `read-file("/dev/stdin")` reads piped text on macOS and Linux. In a project,
  `read-file` reads Hot's file storage and finds neither.

`hot run` also prints the program's last value after its output. End the file
with `null` to print only what the program prints:

```hot
::hello ns

who ::hot::env/get("WHO", "nobody")
println(`Hello, ${who}!`)
null
```

## See Also

- **AGENTS.md** in project root - Quick syntax reference (passive context)
- **hot.dev/docs** - Full online documentation
