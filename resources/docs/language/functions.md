---
description: "Define and call Hot functions, including typed parameters, return values, metadata, handlers, and reusable logic."
---

# Functions

In Hot, everything is a [Var/Value pair](/docs/language/vars-and-values)—function names are Vars, and function definitions are Values.

## Defining Functions

Use `fn` followed by parameters and a body:

{{snippet:functions#basic-functions}}

{{result:functions#basic-functions}}

A **parameter** is a named input declared by a function. An **argument** is an
expression supplied in a call. In `greet fn (name: Str): Str { name }`, `name` is
a parameter; in `greet("Alice")`, `"Alice"` is an argument.

The last expression in the body is the return value—no `return` keyword needed.

### Functions are Flows

The `fn` keyword modifies a **flow** to turn it into a function definition. The default flow is `serial`, which can be omitted:

{{snippet:functions#fn-equivalent-forms}}

You can use other flow types to change how the function body executes:

{{snippet:functions#fn-cond-example}}

See [Flows](/docs/language/flows) for more on `serial`, `parallel`, `cond`, and `cond-all`.

## Calling Functions

Call functions with arguments in parentheses:

{{snippet:functions#calling-functions}}

A call never has a space before `(`. With a space, `name (...)` binds a
variable named `name` to the value in the parentheses, wherever it appears.
So `assert (x)` and `if (x) { ... }` bind variables named `assert` and `if`
instead of calling those functions. `hot check` warns with
`binding-shadows-function` when such a binding shadows a function. Inside a
function body it reports every such binding. At namespace level it reports
the block form, `if (x) { ... }`, and not a bare `assert (x)`.

An index follows the same rule: `xs[0]` reads an element, and `xs [0]` binds
`xs` to a Vec. After a path the value is a deep write, so `m.xs [1]` sets
`m.xs` to `[1]`. In an argument or a pipe stage nothing can be bound, so
`f (x)` there is a parse error.

A name or a call can be indexed, and a name, a call or a lambda can be called.
Bind any other value to a name first: `"abc"[1]` and `do { f }(3)` are parse
errors.

A `(` right after a call calls its result. After a lambda it calls the lambda:

```hot
make-adder fn (n: Int): Fn { (x) { add(x, n) } }

make-adder(1)(5)       // 6
(x) { add(x, 1) }(5)   // 6
```

A parameter or local binding shadows any function with the same name inside
its body, so a higher-order function can name its function parameter freely:

```hot
scale fn (x: Int): Int { mul(x, 2) }

apply fn (x: Int, scale: Fn): Int { scale(x) }   // calls the parameter

apply(3, add(%, 1))   // 4
```

A `lazy` parameter is the exception. It holds a deferred argument, so calling
its name still calls the function.

A function that a namespace defines under a core function's name takes that
name for the whole namespace. Every bare call there reaches it: at any
argument count, with a spread, in a pipe, as a value, above or below its
definition. `hot check` checks those calls against it:

```hot
add fn (a: Str, b: Str): Str { `${a} and ${b}` }

add("salt", "pepper")   // "salt and pepper"
```

Here `add(1, 2)` is a `type-mismatch`, since this `add` takes two `Str`. And
`add(1, 2, 3)` is an `arity-mismatch`. It does not reach the core `add`. Call
the core function by its path, `::hot::math/add(1, 2, 3)`, or give yours
another name. A function imported under a core name works the same way.
Other namespaces still reach the core `add`.

## Qualified Calls

Call functions from other namespaces using the full path:

```hot
upper ::hot::str/uppercase("hello")   // "HELLO"
data ::hot::http/get("https://api.example.com")
```

Or create a function alias:

```hot
uppercase ::hot::str/uppercase

result uppercase("hello")   // "HELLO"
```

Or create a namespace alias:

```hot
::str ::hot::str

result ::str/uppercase("hello")   // "HELLO"
```

## Parameter Types

Types are optional but recommended:

{{snippet:functions#param-types}}

## Nullable Parameters

Use `?` for types that accept null (shorthand for `Type | Null`):

{{snippet:functions#nullable-params}}

{{result:functions#nullable-params}}

## Parameter Constraints

A parameter's type, the parameter list, and the return type can each take a
`where` clause. A failing argument returns a `ConstraintError` before the body
runs:

```hot
withdraw fn (amount: Int, balance: Int)
  where lte(%.amount, %.balance)
  : Int where gte(%, 0)
{
  sub(balance, amount)
}
```

See [Constraints](/docs/language/constraints).

## Long Parameter Lists

A parameter list can span lines, like a call's arguments. A line can hold one
parameter or several, and the return type and `{` can follow the closing `)`
on the same line. A trailing comma after the last parameter is optional:

{{snippet:functions#multiline-params}}

{{result:functions#multiline-params}}

A lambda's parameter list can span lines too. Its `{` must be on the same line
as its closing `)`:

{{snippet:functions#multiline-lambda-params}}

{{result:functions#multiline-lambda-params}}

## Function Overloading

A name can have several versions, each with its own `fn`. They can differ in their parameter counts (arity):

{{snippet:functions#function-overloading}}

Or in their parameter types:

{{snippet:functions#overload-by-arity}}

Versions can also share one `fn`, with commas between them. Both forms define the same function:

{{snippet:functions#overload-with-commas}}

Each version can name its own flow, as in `fn cond (n: Int) { … }`, and have its own `where`. Metadata belongs to the name, [wherever it is written](/docs/language/meta#placement). Every `fn` up to the next name adds a version, so a function whose own name is missing becomes a version of the one above it. `hot check` warns with `duplicate-overload` when two versions take the same parameter types, since only the last is called, and with `unnamed-function` when a `fn` has no name above it at all.

Inside a function body, a `fn` without a name is a value, such as the function that the body returns. Right after a local `type`, it is that type's constructor. Versions of a function or constructor declared there are separated by commas.

Hot dispatches to the correct version based on arguments, whether the call names the function directly or through a namespace (`::time/PlainDate(s)`). A parameter's `Source -> Target` arrow applies the same way to either call.

When overloads of the same arity differ in which parameters are `lazy`, only literal arguments choose between them. A call defers its arguments before their types are known.

## Variadic Functions

A variadic parameter declared with `...` accepts any number of arguments:

{{snippet:functions#variadic-functions}}

### Spread Arguments

`...` in a call passes a Vec's items as separate arguments. It can fill any parameters, and it can sit among written arguments:

{{snippet:functions#spread-arguments}}

A spread's length is only known at runtime. A Vec that doesn't fit any overload fails when the call runs, not at compile time.

Math and comparison functions take any number of arguments, so `add(...xs)` sums a Vec and `lt(...xs)` checks that it's ascending. `add(...[])` is `0` and `mul(...[])` is `1`. The others need at least one value, so `lt(...[])` and `max(...[])` fail. `max(...xs)` needs no starting value, where `reduce(xs, max, 0)` would return `0` for a Vec of negative numbers.

`apply` does the same for a function held as a value, or at the end of a pipe. It takes the data first, as `map` and `reduce` do, and `call` takes the function first:

```hot
apply([1, 2, 3], add)    // 6
[1, 2, 3] |> apply(add)  // 6
call(add, [1, 2, 3])     // 6
```

## Lambdas (Anonymous Functions)

Create inline functions with `(params) { body }`:

{{snippet:functions#lambdas}}

{{result:functions#lambdas}}

Lambdas are just values—assign them to vars:

{{snippet:functions#lambda-as-var}}

### Placeholder Lambdas (`%`)

For single-parameter lambdas, use `%` as shorthand. Hot automatically wraps the expression in a lambda:

```hot
// These are equivalent:
map([1, 2, 3], (x) { mul(x, 2) })
map([1, 2, 3], mul(%, 2))

// Property access:
filter(users, (u) { u.active })
filter(users, %.active)

// In pipelines:
names |> map(%.email) |> filter(ends-with(%, "@company.com"))
```

For multi-parameter lambdas, use `%1`, `%2`, etc. (bare `%` is the same as `%1`):

```hot
reduce([1, 2, 3], add(%1, %2), 0)  // 6
```

#### Where `%` Binds

A `%` binds to the nearest enclosing argument whose parameter is a function (`Fn`). Calls without a function parameter are transparent, so these need no extra syntax:

```hot
sort(map(items, %.value))        // the lambda wraps at map's function argument
length(filter(items, gt(%, 3)))  // the lambda wraps at filter's function argument
```

If no enclosing argument takes a function, the `%` is a compile error.

When a function has overloads, an argument takes a function if any overload
with that many parameters has an `Fn` there. A rest parameter typed `Fn`
takes a `%` lambda in every position it covers.

An implicit `%` lambda can't contain another one. In `map(groups, filter(%, gt(%, 0)))` the first `%` would be each group and the second each element of a group, so Hot rejects it with a `nested-placeholder` error. Write the inner function explicitly:

```hot
map(groups, filter(%, %(gt(%, 0))))
map(groups, filter(%, (n) { gt(n, 0) }))
```

#### Explicit Lambda Boundary: `%(expr)` {#explicit-lambda-boundary}

`%(expr)` creates a lambda exactly where you write it, and every `%` inside it is that lambda's parameter. Use it for a lambda value where no argument takes a function, or for an inner function as above:

```hot
square %(mul(%, %))
map([1, 2, 3], square)  // [1, 4, 9]
```

With no `%` inside, it is a lambda with no parameters. A lambda ignores extra
arguments, so it still works as a callback:

```hot
map([1, 2, 3], %("x"))  // ["x", "x", "x"]
```

Use explicit `(params) { body }` when:
- The lambda has multiple statements
- The parameter is unused (side-effect only)
- Clarity is more important than brevity

## Functions Inside Functions

A function declared inside a function body belongs to that body, as a local
variable does. It is visible from its declaration to the end of the function,
in nested blocks, branches and lambdas too, and nowhere else. Two functions can
each declare a helper of the same name, and a helper can share its name with a
namespace function without replacing it:

```hot
sq fn (x: Int): Int { mul(x, x) }

f fn (): Int {
  sq fn (x: Int): Int { add(x, 1000) }   // only f sees this sq
  sq(1)
}

f()     // 1001
sq(3)   // 9
```

A local function can call one declared after it, so local functions can be
mutually recursive, as long as that name means nothing outside the function.
They take several signatures, typed overloads and variadic parameters, as
namespace functions do. A local function is also a value: returning it, or
passing it to `map`, works, and its calls reach the same signatures. Only its
name stays inside the function.

A local function reads the variables of the function it is declared in, as
they were at its declaration. It keeps them wherever it is called from: a
lambda parameter of the same name does not replace one, and a local function
returned from its function still has them.

```hot
counter fn (step: Int): Fn {
  bump fn (n: Int): Int { add(n, step) }
  (step) { bump(step) }   // this step is the lambda's own
}

by-two counter(2)
by-two(10)   // 12
```

A function declared in a block at the top of a namespace, outside any
function, is a namespace function, as a variable declared there is a
namespace variable.

## Lazy Arguments

Ordinary function arguments are evaluated before the function body runs.
When a parameter is marked `lazy`, its argument expression is deferred until
the function forces it with `do`. This enables short-circuit evaluation:

```hot
if fn
cond (pred: Result, lazy then: Any): Any {
  pred => { do then }
},
cond (pred: Result, lazy then: Any, lazy else: Any): Any {
  pred => { do then }
  => { do else }
}
```

Use `do` to evaluate a lazy argument:

{{snippet:functions#lazy-arguments}}

This is how `if`, `and`, and `or` avoid evaluating unused branches.

A `{ .. }` block given to a lazy parameter runs when the parameter is forced.
A function given to one is a value like any other. `do` gives the function and
doesn't call it:

<!-- hot-check: skip -->
```hot
if(ready, { start() })        // runs start()
if(ready, () { start() })     // a function, which nothing calls
```

A function chosen this way can be called later:

```hot
greet if(formal, () { "Good day" }, () { "Hi" })
greet()                       // calls the one chosen
```

`hot check` warns with `function-never-called` when a function written as an
argument of `if`, `and` or `or` can't be called: the result is dropped, or its
declared type isn't a function.

Lazy arguments are not memoized. Each `do` forces the deferred computation
again. Bind the result of `do` if it will be used more than once, especially
when the argument performs I/O or another side effect:

```hot
use-twice fn (lazy value: Any): Vec {
  forced do value
  [forced, forced]
}
```

This argument-level laziness is separate from `Iter`: a lazy parameter defers
one expression, while an iterator produces sequence elements on demand.

Laziness changes only when an argument is evaluated, not how a `Result` is
handled. To receive a `Result` without consuming it, declare the parameter
`Result`.

## Result Parameters

A parameter declared `Result` receives its argument as it is, an `Err`
included. Any other parameter consumes it: an `Ok` unwraps, and an `Err` halts
before the body runs. This holds however the function is called, directly or
through a higher-order function such as `map`. `if` declares its condition
this way, so an `Err` condition is falsy. See
[Accepting a Result](/docs/language/errors#accepting-a-result).

## Metadata on Functions

Add documentation, test markers, or event handlers:

```hot
// Documentation
greet meta {doc: "Greets a user by name"}
fn (name: Str): Str {
  `Hello, ${name}!`
}

// Test function
test-greet meta ["test"]
fn () {
  assert-eq(greet("World"), "Hello, World!")
}

// Event handler
on-user-created meta {on-event: "user:created"}
fn (event) {
  send-welcome-email(event.data.email)
}

// Scheduled function
daily-cleanup meta {schedule: "@daily"}
fn (event) {
  cleanup-old-records()
}
```

## Core Functions

These functions are available everywhere without imports. See [hot-std](/pkg/hot-std) for full documentation.

**[Math](/pkg/hot.dev/hot-std/hot/math)**: `add`, `sub`, `mul`, `div`, `mod`, `pow`, `round`, `floor`, `ceil`, `rand`

**[Comparison](/pkg/hot.dev/hot-std/hot/cmp)**: `eq`, `ne`, `lt`, `gt`, `lte`, `gte`

**[Logic](/pkg/hot.dev/hot-std/hot/bool)**: `if`, `and`, `or`, `not`, `is-truthy`

**[Collections](/pkg/hot.dev/hot-std/hot/coll)** (eager): `map`, `filter`, `reduce`, `first`, `rest`, `last`, `length`, `concat`, `flatten`, `merge`, `keys`, `vals`, `some`, `all`, `range`, `sort`, `reverse`, `distinct`, `slice`

**[Iterators](/pkg/hot.dev/hot-std/hot/iter)** (lazy): `Iter`, `next`, `collect`, `for-each`, `take` (returns a `Vec`). The core `range` is the eager one above; the lazy range is `::hot::iter/range`.

**[Strings](/pkg/hot.dev/hot-std/hot/str)**: `uppercase`, `lowercase`, `trim`, `split`, `join`, `starts-with`, `ends-with`, `contains`, `replace`

**[Results](/pkg/hot.dev/hot-std/hot/type)**: `ok`, `err`, `is-ok`, `is-err`, `Result`

**[Types](/pkg/hot.dev/hot-std/hot/type)**: `Str`, `Int`, `Dec`, `Bool`, `Vec`, `Map`, `Any`, `Null`, `is-null`, `is-some`

## Tail Call Optimization (TCO)

Hot automatically optimizes tail-recursive functions, enabling stack-safe recursion for any depth.

A call is in **tail position** when its result is returned directly without further processing:

{{snippet:functions#tco-factorial}}

{{result:functions#tco-factorial}}

Use the accumulator pattern to make functions tail-recursive:

```hot
// NOT tail-recursive (result passed to add, not returned)
sum fn (xs: Vec): Int {
  if(is-empty(xs), 0, add(first(xs), sum(rest(xs))))
}

// Tail-recursive with accumulator (stack-safe)
sum fn (xs: Vec): Int { sum-acc(xs, 0) }
sum-acc fn cond (xs: Vec, acc: Int): Int {
  is-empty(xs) => { acc }
  => { sum-acc(rest(xs), add(acc, first(xs))) }
}
```

## Summary

- `fn` modifies a flow to become a function (default is `serial`, omittable)
- Use `fn cond` for conditional functions, `fn parallel` for concurrent execution
- Call with no space before `(`: `func(args)`
- Parameters and local bindings shadow functions with the same name
- A namespace's own or imported function shadows a core function of the same name
- Overload by arity or type, with a `fn` for each version
- A function declared inside a function is visible only in that function
- Use lambdas `(x) { body }` for inline functions, or `%` for concise single-param lambdas
- Mark parameters `lazy` to defer evaluation of their arguments
- Tail-recursive functions are automatically optimized (TCO)
