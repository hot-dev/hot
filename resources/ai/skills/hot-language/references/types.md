# Hot Type System Reference

Hot is gradually typed. It infers and validates statically visible information,
then uses `Any` where a value or shape is unresolved. Known records are checked
structurally, while constructed types and enum variants retain nominal runtime
tags used by matching, serialization, and dispatch.

## Built-in Types

| Type | Description | Literal Example |
|------|-------------|-----------------|
| `Str` | UTF-8 string | `"hello"`, `` `template` ``, `"""block"""`, `` ```block template``` `` |
| `Int` | 64-bit integer | `42`, `-17` |
| `Dec` | Decimal number, not floating point | `3.14`, `-0.5` |
| `Bool` | Boolean | `true`, `false` |
| `Null` | Null value | `null` |
| `Vec` | Ordered collection | `[1, 2, 3]` |
| `Map` | Key-value pairs | `{a: 1, b: 2}` |
| `Fn` | Function | `(x) { x }` |
| `Any` | Any type | - |
| `Bytes` | Byte array | - |
| `Byte` | Single byte (0-255) | - |
| `Result` | Success/Error union | `ok(v)`, `err(e)` |

Int arithmetic whose result doesn't fit in 64 bits returns
`Err("Integer overflow")`, as `div(1, 0)` returns `Err("Division by zero")`
and `mod(1, 0)` returns `Err("Modulo by zero")`. Use `Dec` for larger numbers.

## Type Annotations

Annotations are optional but can be added for clarity:

```hot
// Variable with type
name: Str "Alice"
count: Int 42
ratio: Dec 3.14

// Function parameters and return type
add fn (a: Int, b: Int): Int {
    call-lib(::hot::math/add, [a, b])
}

// Generic types
numbers: Vec<Int> [1, 2, 3]
lookup: Map<Str, Int> {a: 1, b: 2}
```

## Struct Types

Define named record types with the `type` keyword:

```hot
// Define struct
User type {
    id: Str,
    email: Str,
    active: Bool
}

// Construct (type name IS the constructor): name each field...
user User(id: "123", email: "a@b.com", active: true)

// ...or pass one Map, which can be built at runtime
user User({id: "123", email: "a@b.com", active: true})

// Access fields with dot notation
email user.email
is-active user.active
```

### Field Checks

A record's constructor checks each field against its declared type when it
runs, in both forms, the way a function checks a parameter. A value of
another type, such as one from parsed JSON that `hot check` can't see, is
`Err(ConstraintError.Violation)` with the field in its `path`:

```hot
Server type { host: Str, port: Int }

body from-json("{\"host\": \"a.example\", \"port\": \"443\"}")
Server(body)   // Err: constructor of `Server` at `port` expected Int, got Str
```

- Built-in types follow a parameter's rules: `Int` becomes `Dec` at a `Dec`
  field, a whole `Dec` becomes `Int` at an `Int` field, null fails unless the
  type has `?`, and a value of a type over a built-in one (`Port(80)` from
  `Port type Int`) is stored as the value it holds, `80`. This newtype rule
  holds for params, refinements, literal unions, variadics, fields and
  payloads. Returns and bindings unwrap only when their type is checked at
  run time (a refinement or literal union such as `: Pos`); a plain `: Int`
  return or binding keeps `Port(80)` as it is.
- Unlike a parameter, `Vec<T>` and `Map<K, V>` check their contents. The
  error names the item: `values[1]`.
- A record or enum field takes a value of that type, a Map to build it from,
  or what a declared constructor or arrow takes. A variant that holds the
  field's record builds that record: `Holder(ask: Status.Open(ask))` holds an
  `Ask`. Any other record or variant of another type fails (its fields aren't
  copied across), and so does any other value, null included unless the field
  allows it.
- A Map at an enum field builds the one variant it fits. At a closed enum, a
  Map that fits no variant, or more than one, fails. At an open enum it stays
  a Map, for a `_` arm.
- A `Vec<T>` or `Map<K, V>` of a record or enum treats each item or value as
  such a field: `photos: Map<Str, Photo>` builds every value into a `Photo`,
  and a value that can't be one fails.
- A failure in a nested record reports the whole path from the outermost one:
  `constructor of `Order` at `items[2].price` expected Dec, got Str`.
- A missing required field, or a value that no member of a union takes or more
  than one does, is the same `Violation`, so `err-value(r).message` always
  reads: `constructor of `Order` is missing required field(s): total`.
- A hand-written constructor's own `Err` stays as it wrote it, until a record
  holding it refuses: that's a `Violation` at the field, with the `Err` whole
  in `cause`.
- An `Err` given for a field, or among the items or values of a `Vec` or `Map`
  of records or enums, comes back as itself, unless the field is `Any`.
- A type over a built-in one checks its value the same way, at its constructor
  and at a field: with `Meters type Int`, `Meters("x")` and a `distance: Meters`
  field given a Str are both an `Err`, and `hot check` reports the literal.
  `Meters(Feet(3))` is `Meters(3)`; a record or variant (even `E.A(5)`) fails.
  A type over `Any` holds what it's given as it is.
- A type over a `Vec` or `Map` of records or enums builds what it holds:
  `Circles type Vec<Circle>` builds every item into a `Circle`. A `where`
  refinement of one builds them too, and its value stays a plain `Vec` or
  `Map`. A parameter of such a type checks and doesn't build.
- `Any` and `Fn` aren't checked.
- `assoc`, `update`, `merge` and deep-path assignment check the fields they
  write against their declared types, then `where` constraints. A custom
  constructor doesn't run again.
- A constructor given more arguments than any of its definitions takes is an
  error. `Lbl type Str` with `fn (n: Int): Lbl` keeps `Lbl("a")`.
- A record passes `Map` (params, fields, `is-map`, `Map =>`); an enum variant
  or a type over a built-in other than `Map` doesn't, and a variant never
  passes a built-in type such as `Int`.
- An enum variant's payload is checked as a field of that type is:
  `Due.Days("x")` is an Err for `Due enum { Days(Int) }`.

### Named Arguments

`User(id: "123", email: "a@b.com", active: true)` builds the same value as
`User({id: "123", email: "a@b.com", active: true})`. The rules:

- Name every field you pass, in any order. Positional arguments, `...`
  spreads, and pipes can't be mixed in.
- A field whose type allows `null` (`Int?`, `Str | Null`) can be left out.
  Every other field is required.
- The compiler checks the names. A name that isn't a field or a missing
  required field is a `named-argument` error, and a name given twice doesn't
  parse. The Map form checks required fields when it runs and keeps extra
  keys.
- A `%` in a field typed `Fn` becomes a lambda there:
  `Handler(on-event: println(%))`.
- Enum variants with a record payload take names too:
  `Shape.Circle(radius: 5.0)`.
- On a type with custom constructors (`type fn`), named arguments go to the
  default constructor, as the Map form does. The custom constructors don't
  run, and `where` constraints are still checked.
- A type with a one-parameter constructor that takes a Map doesn't take
  named arguments: that constructor decides which keys it reads. Pass it the
  Map.

### Custom Constructors

Add constructor functions with `type fn`. A Map argument still goes to the
type's default Map constructor, which is how a custom constructor builds its
value:

```hot
Point type fn (x: Int, y: Int): Point {
    Point({x, y})
}

// Now construct with positional args
p Point(10, 20)
x p.x  // 10
y p.y  // 20
```

Custom constructors can have multiple arities:

```hot
Email type fn
(value: Str): Email { Email({value,}) },
(local: Str, domain: Str): Email { Email({value: `${local}@${domain}`}) }
```

Write `{value,}` with a trailing comma for a one-field map. `{value}` is a
block that returns `value`, so `Email({value})` would call the
`(value: Str)` constructor again and never return.

A record field or enum payload of such a type builds through the constructor
that takes the value's type, as `Email(value)` would. A
`::hot::time/PlainDate` field takes `"2026-01-02"` this way, and a string
that doesn't parse makes the record an `Err`. A value no constructor takes by
its type is an `Err`.

Empty marker types are useful for tags and capabilities:

```hot
Admin type {}
Guest type {}
```

### Nested Types

```hot
Address type {
    street: Str,
    city: Str,
    zip: Str
}

Person type {
    name: Str,
    address: Address
}

alice Person({
    name: "Alice",
    address: Address({
        street: "123 Main St",
        city: "Springfield",
        zip: "12345",
    })
})

city alice.address.city  // "Springfield"
```

## Literal Union Types

A **literal union** is a type made up of specific literal values — strings,
ints, decs, bools, or `null`. Use the `|` separator after the `type`
keyword:

```hot
// String literal union (enum-like, lowercase values)
Fruit type "apple" | "banana" | "orange"

// Numeric literal union
DiceRoll type 1 | 2 | 3 | 4 | 5 | 6

// Mixed with null (nullable literal union)
OptionalFruit type "apple" | "banana" | null

// Single-literal type (unit type)
A type "A"
```

Literal unions are values of their underlying primitive type — a `Fruit`
**is** a `Str`, a `DiceRoll` **is** an `Int`. They flow into and out of
plain `Str`/`Int` parameters without ceremony.

A closed literal union is also a runtime constraint: a value from outside
the set (from JSON, say) fails where it enters the type, as a
`ConstraintError` (see Constraints below). An `open` union accepts unknown
values of its base type at runtime (a value of another type still fails), so
use `open` for values an external service sends, which it may add to.

A `match` on a closed literal union (named or inline) must be
**exhaustive**, like a closed enum: every member needs an arm, unless a
`_`, `Any`, or type arm (`Str`) covers the rest. A union arm counts each
value it names. A nullable subject (`Fruit?`) also needs a `null` arm.
Otherwise the compiler reports `non-exhaustive-match` with the missing
values:

<!-- hot-check: skip -->
```hot
Severity type "low" | "medium" | "high"

// non-exhaustive-match: missing arms for `"medium"`
rate fn match (s: Severity): Int {
    "low" => { 1 }
    "high" => { 3 }
}
```

Comparing a closed union's value with a literal outside it, as in
`eq(s, "hgih")`, is always false (`ne`: always true), so `hot check` warns
with `impossible-comparison`. `null` and `open` unions aren't checked.

### Open Literal Unions

A literal union may be declared `open` to allow other namespaces (or
later top-level declarations in the same namespace) to add members:

```hot
// Seed the union as open
Fruit type open "apple" | "banana" | "orange"

// Extend with a leading `|` (single-member extension; the leading
// pipe makes the extension obvious at the call site)
Fruit type open | "kiwi"

// Multi-member extension reads naturally without a leading pipe
Fruit type open "mango" | "pineapple"
```

Re-declaring with an existing member is a silent no-op (deduped), not
an error — "include this member" should be safe to repeat.

**Rules:**

1. **Open ⇄ closed mismatch is an error**
   (`open-literal-union-mismatch`). Once a literal union is declared
   open it can only be extended `open`, and once declared closed it
   cannot be re-opened. Mixing the two raises a diagnostic that points
   at both spans.
2. **Extensions must be top-level.** A `Foo type open | "x"` inside a
   function body is rejected with `open-literal-union-mismatch` because
   nested extensions make the accumulated member set hard to reason
   about from the outside.
3. **`open` only applies to literal unions.** Adding `open` to a
   non-literal alias (e.g., `Foo type open Int`) is rejected with
   `open-literal-union-mismatch`.
4. **Extensions live in the same namespace as the seed.** The
   accumulated member set is per-namespace; two namespaces that
   declare `Fruit` with different members are unrelated types
   (cross-namespace short-name collisions are independent — use FQNs
   to disambiguate when imported).

#### Migration recipe: closed → open

To open a previously closed literal union for extension, prefix the
seed declaration with `open`:

```hot
// Before — closed (no extension allowed)
HttpMethod type "GET" | "POST" | "PUT" | "DELETE" | "PATCH"
```

```hot
// After — open (additional members can be added in the same namespace)
HttpMethod type open "GET" | "POST" | "PUT" | "DELETE" | "PATCH"
```

Existing call sites and pattern matches require no changes. New
members are added by re-declaring at the top level of the *same*
namespace:

```hot
// In the same namespace that declared the open seed
HttpMethod type open | "CONNECT"
HttpMethod type open | "TRACE"
```

## Constraints (`where`)

A `where` clause refines a type with a predicate. `%` is the value being
checked, or use a one-parameter lambda:

```hot
Port type Int where between(%, 1, 65535)        // untagged: values stay Ints
Username type Str where (s) { between(length(s), 3, 20) }

Order type {
    items: Vec<LineItem> where between(length(%), 1, 100),   // field
    tags: Vec<Str where lte(length(%), 32)>,                 // element
    discount: Int,
    subtotal: Int,
} where lte(%.discount, %.subtotal)                          // invariant

retry fn (attempt: Int where gt(%, 0)): Int where lte(%, 30000) { ... }

withdraw fn (amount: Int, balance: Int)
    where lte(%.amount, %.balance)        // precondition: % is {amount, balance}
    : Int where gte(%, 0)
{
    sub(balance, amount)
}

limit: Int fetch-limit() where gt(%, 0)   // binding; `where` may start the next line
```

**Rules:**

- A value that fails is a `Result.Err` holding `ConstraintError.Violation`
  (or `EvaluationFailed`, `BudgetExceeded`) with `message`, `constraint`,
  `predicate`, `boundary`, `path` (e.g. `["items", 2, "price"]`),
  `declared-type`, `value-type`, `function`, `parameter`, `location`.
  `EvaluationFailed` adds `cause`, as does a `Violation` from a hand-written
  constructor inside a record; `BudgetExceeded` adds `budget` and `limit`. Hot
  never adds the value itself.
  `match err-value(r) { ConstraintError.Violation => ... }` tells them apart.
- Checks run at typed bindings, parameters (before the body), the
  precondition (after the parameters), return values (success only),
  constructors, and updates (`assoc`, `assoc-in`, `update`, `update-in`,
  `merge`, deep-path assignment, `postwalk`, `prewalk`), including typed
  values nested inside the one changed. Map spread and transforms return
  plain maps and aren't checked. A failed deep-path assignment through a
  plain map returns the error from the function.
- An enum's own `where` runs whenever a variant is built. A type declared
  inside a function body is checked the same way; its predicate can't read
  the function's variables.
- Refinement values have no type tag: `add(port, 1)` is an `Int`,
  `is-type(443, Port)` runs the predicate, and a `Port =>` match arm is a
  guard. A struct keeps its tag. `is-type` and arms convert nothing:
  `is-type(443.0, Port)` and `is-type(Meters(5), Int)` are false.
- A refinement of a declared type keeps its check: `Short type Name where …`
  takes only a `Name`'s strings, `Adult type Person where …` only a `Person`.
- Predicates return a `Bool` (truthy doesn't pass), are pure (no clock,
  random, env, ctx, files, stores, HTTP, events, tasks), and run within a
  budget. They run at namespace scope: top-level values and functions are
  visible, but parameters and locals are not, even for a `where` inside a
  function body. Use a precondition to relate parameters.
- `length` of a `Str` counts UTF-8 bytes (`length("café")` is `5`). Tool
  schemas therefore don't turn `Str` length bounds into `minLength` or
  `maxLength`; literal unions export as typed `enum`s.
- The `%` rule applies: `where all(%, gt(%, 0))` is `nested-placeholder`;
  write `where all(%, (n) { gt(n, 0) })`.
- At a constrained boundary only exact numbers convert: `5.0` becomes `5`;
  `7.9` and `"5"` fail. Convert explicitly (`Port(Int(s))`).
- One `where` per binding or type (`duplicate-where`); a binding-level
  `where` needs a declared type (`where-requires-type`); refined `lazy`
  parameters are `unsupported-constraint`; a predicate that isn't a function
  of one value, or a parameter predicate that uses another parameter, is
  `invalid-constraint`. `hot check` reports non-Bool predicates
  (`constraint-not-bool`) and impure ones (`impure-constraint`).
- `hot check` reports a literal that fails (`constraint-violation`) when it is
  a typed binding's value (top level or in a body), a refined type's
  argument (`Port(0)`), an argument to a constrained parameter, a field of
  a record constructor call, named or Map form (the error names the field
  path), or an enum variant's payload (`Due.Hours(0)`). A record invariant is checked when every field it reads is a
  literal. It evaluates core comparisons, `between`, `in`, `and`/`or`/`not`,
  `if`, `is-null`, `length`, `starts-with`/`ends-with`/`contains`, top-level
  literal values, and the program's own functions with untyped or
  `Str`/`Int`/`Dec`/`Bool`/`Any` parameters, within a budget. Anything else
  (a computed value, another function) is checked only at run time.
- `where` is reserved: it can't name a binding or a function.

## Enum Types

Define variant/union types with the `enum` keyword:

```hot
// Simple enum (no data)
Direction enum {
    Up,
    Down,
    Left,
    Right
}

// Construct
dir Direction.Up

// Compare
is-up eq(dir, Direction.Up)
```

### Enums with Data

```hot
// Define types for variants that carry data
Circle type { radius: Dec }
Rectangle type { width: Dec, height: Dec }

// Define enum with typed variants
Shape enum {
    Circle(Circle),
    Rectangle(Rectangle),
    Point  // No data
}

// Construct, naming the payload's fields or passing a Map
circle Shape.Circle(radius: 5.0)
rect Shape.Rectangle({width: 10.0, height: 20.0})
point Shape.Point

// Access fields on variant values
radius circle.radius  // 5.0
width rect.width      // 10.0
```

A payload can be any type expression (`Vec<Ask>`, `Map<Str, Int>`, `Ask?`,
`Ask | Str`). Its data is checked as a record field of that type would be:

```hot
Ask type { key: Str }
Status enum { One(Ask), Many(Vec<Ask>), Maybe(Ask?), Done }

many Status.Many([Ask(key: "a"), {key: "b"}])  // each item is built as an Ask
none Status.Maybe(null)
```

A payload can be a refinement or literal union, named or inline with `where`.
It is checked as a record field of that type is, and stays a plain value:

```hot
Positive type Int where gt(%, 0)
Due enum { Hours(Positive), Days(Int where gt(%, 0)), Done }

Due.Hours(4)   // Due.Hours(4)
Due.Days(n)    // Err(ConstraintError.Violation) when n is 0
```

### Pattern Matching on Enums

Use `match` flow to handle enum variants. Access the matched value directly through the matched variable:

```hot
area fn match (shape: Shape): Dec {
    Shape.Circle => { mul(3.14159, mul(shape.radius, shape.radius)) }
    Shape.Rectangle => { mul(shape.width, shape.height) }
    Shape.Point => { 0.0 }
}
```

`match` on a closed enum must be **exhaustive**: every variant either has its
own arm or a `_` default arm catches the rest. The compiler rejects
non-exhaustive matches (`non-exhaustive-match`).

### Enums from Other Namespaces

Import the enum type (`Shape ::geo/Shape`, then `Shape.Circle(...)`), or name
the variant in full. Qualified variants work in calls, as values, in `match`
arms, and as aliases. A variant's payload type can be qualified too:

<!-- hot-check: skip -->
```hot
b ::geo/Shape.Circle(radius: 2.0)
c ::g/Shape.Circle({radius: 3.0})        // ::g is an alias of ::geo
d ::geo/Shape.Dot                        // unit variant: the value
Circle ::geo/Shape.Circle                // variant alias: the constructor
Form enum { Round(::geo/Circle), Flat }  // qualified payload type
```

### Variants as Parameter Types

A parameter type can name one variant, in full if it's from another namespace. A sibling overload that declares the enum takes the other variants:

```hot
Circle type { radius: Dec }
Shape enum { Circle(Circle), Dot }

area fn
(s: Shape.Circle): Dec { mul(s.radius, s.radius) },
(s: Shape): Dec { 0.0 }

radius fn (s: ::geo/Shape.Circle): Dec { s.radius }
```

Like other user types, it isn't checked at the call: a lone `(s: Shape.Circle)` still receives another variant as it is.

### Open Enums

Add the `open` modifier to make an enum extensible — any module may register
new variants by declaring an arrow `Source -> Enum.Variant`. An open enum
with no seed variants is a pure extension point:

```hot
// Pure extension point
Plugin enum open { }

// Open enum with initial variants
Animal enum open {
    Dog,
    Cat
}
```

Because the variant set of an open enum is unbounded, `match` on an open
enum **must** include a `_` default arm — the compiler reports
`open-enum-match-missing-default` otherwise.

```hot
describe-animal fn match (a: Animal): Str {
    Animal.Dog => { "dog" }
    Animal.Cat => { "cat" }
    _ => { "unknown" }     // required for open enums
}
```

### Arrow Enrollment

Arrows do double duty for open enums: they register a new variant **and**
synthesize the variant constructor. The bodyless form is the most concise:

```hot
Animal enum open { Dog, Cat }
Bird type { species: Str, wingspan: Dec }
Bird -> Animal.Bird       // enrolls Bird as Animal.Bird

eagle Animal.Bird(species: "Eagle", wingspan: 2.1)
```

The variant name can differ from the source type name — this is a
**role-shaped variant**:

```hot
Animal enum open { Dog, Cat }
Lizard type { length-cm: Dec }
Lizard -> Animal.Reptile  // variant is Animal.Reptile, payload is Lizard
```

Declaring the same arrow twice in different locations is an error
(`ambiguous-type-implementation`) and points at both source spans.

## Result Type

`Result` is a built-in enum for error handling:

```hot
// Create results
success ok("value")
failure err("something went wrong")

// Check result type
is-ok(success)   // true
is-err(failure)  // true

// Pattern match (access value through the matched variable)
handle fn match (r: Result): Str {
    Result.Ok => { `Got: ${r}` }
    Result.Err => { `Error: ${r}` }
    _ => { `Unknown: ${r}` }
}

// Common pattern (return type is the success type, not Result)
safe-divide fn (a: Int, b: Int): Int {
    if(eq(b, 0), err("Division by zero"), ok(div(a, b)))
}
```

## Type Coercion

Define conversions between types with the `->` syntax:

```hot
// Define how Date converts to Str
Date type { year: Int, month: Int, day: Int }

Date -> Str fn (d: Date): Str {
    `${d.year}-${pad(d.month)}-${pad(d.day)}`
}

// Now Date automatically converts where Str is expected
today Date({year: 2024, month: 1, day: 15})
message `Today is ${today}`  // Uses the coercion
```

### Explicit Coercion

Use the type name as a function to explicitly convert:

```hot
num 42
text Str(num)  // "42"

str "123"
n Int(str)     // 123
```

### Multiple Coercions

A type can have multiple coercion targets:

```hot
User type { id: Str, name: Str, email: Str }

User -> Str fn (u: User): Str {
    `${u.name} <${u.email}>`
}

User -> Map fn (u: User): Map {
    {id: u.id, name: u.name, email: u.email}
}
```

Coercions are direct and one-hop. Hot does not search a chain such as
`A -> B -> C` when a call requires `C`. Multiple applicable direct arrows are
ambiguous rather than silently ordered.

### Top-Level Only

Arrow declarations (`Source -> Target`) **must live at the top level of a
namespace** (`nested-type-implementation`). A nested arrow inside a
function body is rejected by the type checker because arrows mutate the
global implementation registry, so a nested arrow is a hidden global side
effect: another part of the program could pick up the implementation
without the user ever seeing it referenced near where it was declared.

```hot
::myapp::shipping ns

// Top level — OK
Inches type { value: Dec }
Centimeters type { value: Dec }

Inches -> Centimeters fn (i: Inches): Centimeters {
    Centimeters({value: mul(i.value, 2.54)})
}

normalize fn (i: Inches): Centimeters {
    // Inside a function body — using the arrow is fine.
    Centimeters(i)

    // But declaring one here would be nested-type-implementation:
    //   Inches -> Str fn (i: Inches): Str { `${i.value}in` }   // ❌ nested-type-implementation
}
```

Local **type** definitions (struct/enum/literal aliases) inside function
bodies are still allowed — those are scoped name resolutions and don't
mutate any cross-function registry. The rule is symmetrical with the
top-level-only rule for [open literal union extensions](#open-literal-unions):
every form of type-system declaration that has *global* effects (open
literal-union extensions, arrows) must be top-level.

If you find yourself wanting a nested arrow in a test for hygiene, lift
the (type, arrow) pair to the top level of the test's namespace and rely
on per-test type renames (e.g., `OrderForRecursionTest`) to keep them
distinct.

## Generic Types

Hot has no type parameters: in `fn (x: T): T`, `T` is an unresolved type.
Use `Any`, a union, or a concrete type:

```hot
identity fn (x: Any): Any { x }

first-item fn (items: Vec<Any>): Any {
    items[0]
}

pair fn (a: Any, b: Any): Map {
    {first: a, second: b}
}
```

### Generic Type Declarations

```hot
// Vec with element type
numbers: Vec<Int> [1, 2, 3]
names: Vec<Str> ["alice", "bob"]

// Map with key and value types
scores: Map<Str, Int> {alice: 100, bob: 95}

// Nested generics
matrix: Vec<Vec<Int>> [[1, 2], [3, 4]]

// Function types
mapper: Fn<Int, Str> (n) { Str(n) }
predicate: Fn<Str, Bool> (s) { gt(length(s), 0) }
```

## Type Inference

Hot infers types from usage:

```hot
// Inferred as Int
count 42

// Inferred as Vec<Int>
numbers [1, 2, 3]

// Inferred from function return
result add(1, 2)  // Int

// Inferred from map literal
config {debug: true, port: 8080}  // Map<Str, Any>
```

Inference is best-effort rather than whole-program proof. A known record can be
checked against a required field shape; an unresolved `Map<Any, Any>` may be
accepted and fail later when code requires a missing field. Add annotations at
trust boundaries when stronger diagnostics matter.

## Optional and Nullable Types

Use `?` suffix for optional types, or explicit union with `Null`:

```hot
// Optional field in struct
Config type {
    host: Str,
    port: Int?,      // Optional Int
    timeout: Int?
}

// Check for null
process fn (cfg: Config): Int {
    if(is-null(cfg.port), 8080, cfg.port)
}
```

`?` means the value may be `null`; it does **not** make an argument omittable.
Callers must still pass a value or `null`. Use function overloading when you
want a shorter call form:

```hot
greet fn
(name: Str): Str { greet(name, null) },
(name: Str, title: Str?): Str {
    if(is-null(title), `Hello ${name}`, `Hello ${title} ${name}`)
}
```

## Untyping for Serialization

Typed values carry a transparent runtime wrapper, not a source-level reflection
API. Use normal field access, `match`, and `is-type`; do not construct or inspect
the wrapper metadata directly. `to-json` preserves nominal identity with Hot's
tagged JSON representation, and `from-json` restores it. The serialized tag is
an implementation boundary, not an alternate source-level type-construction or
reflection API. Call `untype` first when an API or storage system expects
untagged maps:

```hot
User type { id: Str, email: Str }
user User({id: "u1", email: "a@example.com"})

to-json(user)          // tagged JSON that preserves the User type
to-json(untype(user))  // {"id":"u1","email":"a@example.com"}
```

`untype` keeps a variant's name: a variant with no payload becomes its name,
and one with a payload a Map from its name to the payload. A `Result` isn't
data of its own, so `untype(ok(5))` is `5`.

```hot
untype(Outcome.Passed)           // "Passed"
untype(Status.NotOwed("no tax")) // {NotOwed: "no tax"}
```

A record or variant field of an enum type reads that form back, so
`Filing(untype(filing))` rebuilds the same value. Read a payload in code with
`match` or field access, not `untype`.

`::hot::store` keeps typed values as they are, nested variants included. Call
`untype` first only when something else reads the store as plain JSON, and
rebuild with the constructor after `get`.

## Named Unions

A union of declared types is structural: with `Order type Draft | Paid`, a
`Draft` is an `Order` (`is-type`, an `Order =>` arm, an `(o: Order)`
overload). `Order(draft)` returns `draft` unchanged, still a `Draft`; a Map
builds the one member it fits.

## Overload Dispatch

Same-arity overloads are chosen by argument values at run time. Best first:
a satisfied refinement/literal union; the exact type (a variant at its enum
too); a union member, record at `Map`, or plain Map at a record type; a
conversion (newtype at its base, `Int`↔`Dec`, or a plain value at a newtype
over its kind); `Any`; an arrow. So `(x: Int | Str)` takes `1` before
`(x: Dec)`. A declared type the
argument isn't takes nothing; a same-named type from another namespace is a
different type; any function value (`length`, a var-imported fn) is `Fn`. If
nothing fits, an overload with a built-in param refuses with a
`ConstraintError`, else the call halts ("No overload of `f` ... accepts").

## Type Aliases

Create aliases for complex types:

```hot
// Alias for a complex type
UserMap type Map<Str, User>

// Use the alias
users: UserMap {}
```
