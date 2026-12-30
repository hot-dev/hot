# Hot Syntax Reference

Complete syntax reference for the Hot programming language.

## Assignment

Variables are assigned without `=`. The name comes before the value:

```hot
// Simple assignment
name "Alice"
count 42
active true

// With type annotation
name: Str "Alice"
count: Int 42
ratio: Dec 3.14

// From expressions
doubled mul(count, 2)
greeting `Hello, ${name}!`
```

### Deep Path Assignment

Build nested maps and vectors by assigning to paths:

```hot
user.name "Bob"
user.email "bob@example.com"
user.settings.theme "dark"

config.servers[0] "api.example.com"
config.servers[1] "db.example.com"

items[] "first"              // append to vector
items[] "second"
shopping.items[] "apple"     // append to nested vector
```

**Whitespace matters for function calls:**
- `add(1, 2)` - calls the function `add`
- `add (1, 2)` - binds a new variable named `add` to the value in the
  parentheses; it never calls `add`

This holds everywhere: at top level and in function bodies, blocks, branches,
and flows. `assert (x)`, `not (x)`, and `if (x) { ... }` are bindings, not
calls. `hot check` warns (`binding-shadows-function`) when such a binding
shadows a function.

## Namespace Declaration

Every file must start with a namespace:

```hot
::myapp::users ns
```

Namespace paths use `::` as separator. The `ns` keyword marks the declaration.

## Namespace Aliasing

Create short aliases for frequently used namespaces:

```hot
// Alias syntax: ::short ::full::path
::http ::hot::http
::env ::hot::env
::db ::myapp::database

// Use the alias
port ::env/get("PORT", "3000")
response ::http/get(url)
```

## Importing Items

Import specific items from namespaces:

```hot
// Import a type
HttpResponse ::hot::http/HttpResponse

// Import a function (creates local binding)
get-env ::hot::env/get
```

## Functions

A **parameter** is a named input declared by a function; an **argument** is an
expression supplied in a call. In the definition below, `name` is a parameter.
In `greet("Alice")`, `"Alice"` is an argument.

### Basic Function

```hot
greet fn (name: Str): Str {
    `Hello, ${name}!`
}
```

### Long Parameter Lists

A parameter list can span lines. A line can hold one parameter or several,
and `): ReturnType {` can close the list on its last line. The trailing comma
is optional:

```hot
format-price fn (
    amount: Dec,
    currency: Str, symbol: Str?,
): Str {
    if(symbol, `${symbol}${amount}`, `${amount} ${currency}`)
}
```

### Multi-arity (Overloaded)

```hot
slice
fn (coll: Vec, start: Int): Vec { ... }
fn (coll: Vec, start: Int, end: Int): Vec { ... }
```

Overloads can differ by arity or parameter type:

```hot
describe
fn (id: Int): Str { `#${id}` }
fn (name: Str): Str { name }
```

Versions can also share one `fn`, with commas between them. It means the same,
and it is the only form that Hot 3.0.34 and older take: they silently drop a
second `fn`.

```hot
greet fn
(name: Str): Str { `Hello, ${name}!` },
(name: Str, title: Str): Str { `Hello, ${title} ${name}!` }
```

`meta` belongs to the name, whether it comes before, between or after the
versions. Every `fn` up to the next name adds a version, so a function that is
missing its own name joins the one above it. `hot check` reports
`duplicate-overload` when two versions take the same parameter types, and
`unnamed-function` when a `fn` has no name above it.

Inside a function body, a `fn` without a name is a value the body can return,
or the constructor of a `type` right before it. There, separate versions with
commas.

Variadic parameters use `...` and must come last:

```hot
sum fn (...nums: Int): Int {
    reduce(nums, add(%1, %2), 0)
}
```

A call spreads a Vec into arguments with `...`, anywhere among written ones:

```hot
add(...numbers)
add(1, ...numbers)
```

### Lambdas

```hot
// Untyped
doubled map(numbers, (x) { mul(x, 2) })

// Typed
parsed map(strings, (s: Str): Int { Int(s) })

// Parameters on several lines: `{` stays on the line of the closing `)`
total reduce(items, (
    sum: Int,
    item: Map,
): Int {
    add(sum, item.price)
}, 0)
```

A lambda's `{` must be on the same line as its closing `)`. With `{` on the
next line, the parentheses are not a parameter list.

`_` is not a parameter name. Name a parameter you don't use, as in
`(acc, i) { add(acc, 1) }`.

### Placeholder Lambdas (`%`)

`%` in a function argument creates an implicit lambda. Bare `%` is shorthand for `%1`, the first lambda parameter. Use `%1`, `%2`, etc. for multi-parameter lambdas.

```hot
doubled map(numbers, mul(%, 2))     // (x) { mul(x, 2) }
names map(users, %.name)            // (x) { x.name }
same map(items, eq(%, %))           // (x) { eq(x, x) }

// Multi-parameter
sum reduce(nums, add(%1, %2), 0)    // (a, b) { add(a, b) }

// Works in pipes
users |> filter(gt(%.age, 18)) |> map(%.name)
```

**Where `%` binds:** A `%` binds to the nearest enclosing argument whose parameter is a function (`Fn`). A `%` with no such argument is a compile error. Calls without a function parameter are transparent, so these need no `%(...)`:

```hot
sort(map(items, %.value))                 // lambda wraps at map, not sort
length(filter(items, gt(%, 3)))           // lambda wraps at filter, not length
```

**No nested implicit lambdas:** An implicit `%` lambda can't contain another one. In `map(groups, filter(%, gt(%, 0)))` the first `%` would be each group and the second each element of a group, so Hot rejects it with a `nested-placeholder` compile error. Write the inner function explicitly:

```hot
map(groups, filter(%, %(gt(%, 0))))
map(groups, filter(%, (n) { gt(n, 0) }))
```

**Explicit lambda boundary `%(expr)`:** `%(expr)` creates a lambda exactly where you write it, and every `%` inside it is that lambda's parameter. Use it for a lambda value where no argument takes a function, or for an inner function as above:

```hot
square %(mul(%, %))
map([1, 2, 3], square)                    // [1, 4, 9]
```

### Constraints (`where`)

`where` follows a type, a binding's value, a declaration, or a parameter
list. Its predicate uses `%` or a one-parameter lambda (see
[types.md](types.md) for the rules):

```hot
Port type Int where between(%, 1, 65535)
Window type { start: Int, finish: Int } where lte(%.start, %.finish)
f fn (n: Int where gt(%, 0)) where lte(%.n, 9): Int where gte(%, 0) { n }
max-retries: Int 3 where between(%, 0, 10)
```

A long signature can continue on later lines. The parameter list can hold
one or more parameters per line, and the precondition `where`,
`: ReturnType`, and `{` can each start their own line. `): ReturnType {` can
also close the list on one line. A lambda's `{` must stay on the line of its
`)`.

### Optional Arguments

```hot
// Hot does not use `=` default parameter syntax.
// Define multiple arities instead.
greet
fn (name: Str): Str { greet(name, "Hello") }
fn (name: Str, greeting: Str): Str {
    `${greeting}, ${name}!`
}
```

`Str?` means "may be null"; it does not make the argument omittable. Pass
`null` explicitly or define another arity.

### Named Arguments

A record type's constructor takes its fields by name:

```hot
User type { name: Str, email: Str, age: Int? }
Circle type { radius: Dec }
Shape enum { Circle(Circle), Point }

ada User(name: "Ada", email: "ada@example.com")   // age may be left out
circle Shape.Circle(radius: 5.0)                  // enum variant payload
```

Named arguments are for record types and enum variants only, for now. A
function call is positional. See [types.md](types.md#named-arguments) for the
rules.

### Function Aliases

Bind local names to functions or types from another namespace. Aliases can
carry metadata, which is common for webhooks, schedules, and agent handlers:

```hot
HttpRequest ::hot::http/HttpRequest
http-request ::hot::http/request

handle-signup fn (request: HttpRequest): Map {
    {ok: true, body: request.body}
}

signup-webhook
meta {webhook: {service: "leads", path: "/signup"}}
handle-signup
```

### Local Names Shadow Functions

A parameter or local binding shadows any function with the same name inside
its body, for calls and references:

```hot
scale fn (x: Int): Int { mul(x, 2) }

apply fn (x: Int, scale: Fn): Int { scale(x) }   // calls the parameter
```

A `lazy` parameter does not shadow: calling its name calls the function.

## Operators as Functions

Hot has no infix operators. Use functions instead:

| Operation | Function | Example |
|-----------|----------|---------|
| `a + b` | `add(a, b)` | `add(1, 2)` → `3` |
| `a - b` | `sub(a, b)` | `sub(5, 3)` → `2` |
| `a * b` | `mul(a, b)` | `mul(2, 3)` → `6` |
| `a / b` | `div(a, b)` | `div(10, 2)` → `5` |
| `a % b` | `mod(a, b)` | `mod(7, 3)` → `1` |
| `a == b` | `eq(a, b)` | `eq(1, 1)` → `true` |
| `a != b` | `ne(a, b)` | `ne(1, 2)` → `true` |
| `a < b` | `lt(a, b)` | `lt(1, 2)` → `true` |
| `a > b` | `gt(a, b)` | `gt(2, 1)` → `true` |
| `a <= b` | `lte(a, b)` | `lte(1, 1)` → `true` |
| `a >= b` | `gte(a, b)` | `gte(2, 1)` → `true` |
| `a && b` | `and(a, b)` | `and(true, false)` → `false` |
| `a \|\| b` | `or(a, b)` | `or(true, false)` → `true` |
| `!a` | `not(a)` | `not(true)` → `false` |
| `-a` | `sub(0, a)` | `sub(0, 5)` → `-5` (there is no `neg`; a literal `-5` is fine) |

### Whole-Number Division

`div` of two Ints is an Int only when it comes out even. Otherwise it is a
Dec: `div(6, 2)` is `3` and `div(7, 2)` is `3.5`. Turn it into an Int
explicitly:

| Call | 7 by 2 | -7 by 2 | Rounds |
|------|--------|---------|--------|
| `Int(div(a, b))` | `3` | `-3` | toward zero |
| `floor(div(a, b))` | `3` | `-4` | down |
| `round(div(a, b))` | `4` | `-4` | to the nearest, a half to the even one: `round(2.5)` is `2` |
| `mod(a, b)` | `1` | `-1` | the remainder that goes with `Int(div(a, b))` |

`mod` takes the sign of `a`. For an index that wraps around, use
`mod(add(mod(a, b), b), b)`, which is never negative when `b` is positive.

## Conditionals

### if Function

```hot
// if(condition, then-value, else-value)
result if(gt(x, 0), "positive", "non-positive")

// Nested
result if(gt(x, 0), "positive", if(eq(x, 0), "zero", "negative"))
```

### cond Flow

```hot
classify fn cond (x: Int): Str {
    lt(x, 0) => { "negative" }
    eq(x, 0) => { "zero" }
    => { "positive" }   // Default (no condition)
    // _ => { ... }      // Also valid — Rust-style wildcard default
}
```

## Collections

### Vectors (Arrays)

```hot
numbers [1, 2, 3, 4, 5]
first numbers[0]        // Use brackets, not dot notation
len length(numbers)     // 5
```

Brackets take a literal or a name. For an index you work out, use `get`, or
bind it to a name first:

```hot
numbers [1, 2, 3, 4, 5]
i 1
second numbers[i]                  // 2
third get(numbers, add(i, 1))      // 3; numbers[add(i, 1)] is a parse error
last-i sub(length(numbers), 1)
final numbers[last-i]              // 5
```

Past either end, both give `null`. `get` takes a default as well:
`get(numbers, 9, 0)` is `0`. A negative index doesn't count from the end.

### Maps

```hot
person {name: "Alice", age: 30}
name person.name        // Dot notation for string keys
age get(person, "age")  // Or use get()
```

### Map Field Punning

Bare identifiers in map literals expand to `key: key`:

```hot
name "Alice"
email "a@b.com"
user {name, email, active: true}   // {name: name, email: email, active: true}

// IMPORTANT: {x} is a block expression (returns value of x), NOT a punned map!
// Single-key punning needs a trailing comma to disambiguate from a block
point {x,}                          // {x: x}  — note the trailing comma
wrong {x}                           // returns value of x, NOT {x: x}
```

### Vec Spread

Flatten existing vectors into a new vector literal with `...`:

```hot
a [1, 2, 3]
b [4, 5]
combined [...a, ...b]           // [1, 2, 3, 4, 5]
with-extras [0, ...a, 99]      // [0, 1, 2, 3, 99]
clone [...a]                    // [1, 2, 3] (shallow copy)
```

Spread and non-spread elements can be freely mixed. For simple concatenation, `concat(a, b)` also works.

### Map Spread

Spread a base map into a new map literal:

```hot
defaults {timeout: 5000, retries: 3}
config {...defaults, retries: 5}    // {timeout: 5000, retries: 5}
```

Later keys win — spread entries can be selectively overridden. Multiple spreads and explicit keys can be mixed in any order.

### Trailing Commas

Trailing commas are accepted in all list contexts (function args, vec/map literals, parameters, etc.):

```hot
items [1, 2, 3,]
opts {a: 1, b: 2,}
result add(1, 2,)
```

## Template Strings

Use backticks with `${}`:

```hot
name "Alice"
greeting `Hello, ${name}!`
math `1 + 2 = ${add(1, 2)}`
```

### Block Template Strings

For multi-line interpolated content with indent-awareness, use block template strings (triple backticks):

```hot
table "users"
query ```
    SELECT * FROM ${table}
    WHERE active = true
    ```
// Result: "SELECT * FROM users\nWHERE active = true"
```

Triple-backtick block template strings are **indent-aware** (like `"""`) and support **`${}` interpolation** (like single backtick). No escape processing — backslashes are literal. Single and double backticks inside are fine; only three consecutive backticks close the string.

## Pipe Operator

The piped value becomes the **first** argument:

```hot
// 5 |> add(2) becomes add(5, 2)
result 5 |> add(2) |> mul(3)  // 21

// With collections
result [1, 2, 3]
    |> map((x) { mul(x, 2) })
    |> filter((x) { gt(x, 3) })
    |> reduce((acc, x) { add(acc, x) }, 0)
```

## Comments

```hot
// Single line comment

/*
 * Multi-line
 * comment
 */
```

## Metadata

Attach metadata to definitions:

```hot
// Array syntax for simple tags
test-add meta ["test"]
fn () { ... }

// Object syntax for key-value pairs
on-event meta {on-event: "user:created"}
fn (event) { ... }

// Combined
handler meta ["deprecated", {on-event: "old:event"}]
fn (event) { ... }
```

## Built-in Types

| Type | Description | Example |
|------|-------------|---------|
| `Str` | String | `"hello"`, `` `template` ``, `"""block"""`, `` ```block template``` `` |
| `Int` | Integer | `42` |
| `Dec` | Decimal, not floating point | `3.14` |
| `Bool` | Boolean | `true`, `false` |
| `Null` | Null value | `null` |
| `Vec` | Vector/Array | `[1, 2, 3]` |
| `Map` | Key-value map | `{a: 1}` |
| `Fn` | Function | `(x) { x }` |
| `Any` | Any type | - |
| `Bytes` | Byte array | - |
| `Byte` | Single byte | - |
| `Result` | Ok/Err union | `ok(value)`, `err(msg)` |

## Generic Types

```hot
// Vec with element type
numbers: Vec<Int> [1, 2, 3]

// Map with key and value types
scores: Map<Str, Int> {alice: 100, bob: 95}

// Function type
mapper: Fn<Int, Int> (x) { mul(x, 2) }
```
