---
title: "Operators and Precedence"
section: "Language"
order: 13
description: "Complete operator reference: symbols, precedence, associativity, and newline-sensitivity rules."
---

# Operators and Precedence

This page is the authoritative reference for every operator silt recognises, what it does, how tightly it binds, and which operators are newline-sensitive.

## Operator Table

Operators are listed from **lowest precedence** (binds loosest) to **highest precedence** (binds tightest). Every infix operator is left-associative.

| Precedence | Operator        | Kind           | Meaning                                            |
|-----------:|-----------------|----------------|----------------------------------------------------|
|         20 | `\|\|`          | infix          | Boolean OR (short-circuiting)                      |
|         30 | `&&`            | infix          | Boolean AND (short-circuiting)                     |
|         40 | `==`, `!=`      | infix          | Equality / inequality                              |
|         50 | `<`, `>`, `<=`, `>=` | infix     | Ordered comparison                                 |
|         55 | `\|>`           | infix          | Pipe: `x \|> f` = `f(x)`                           |
|         60 | `..`            | infix          | Inclusive range                                    |
|         70 | `+`, `-`        | infix          | Addition, subtraction (newline-sensitive)          |
|         80 | `*`, `/`, `%`   | infix          | Multiplication, division, modulo                   |
|         90 | `-x`, `!x`      | **prefix**     | Numeric negation, boolean NOT                      |
|         95 | `as`            | infix          | Type ascription: `expr as Type`                    |
|        115 | `{ ... }`       | postfix        | Trailing closure (only on same line as call)       |
|        120 | `f(...)`        | postfix        | Function call                                      |
|        120 | `?`             | **postfix**    | Error propagation (`Result` / `Option`)            |
|        130 | `.`             | infix/postfix  | Field access, `expr.{ ... }` record update         |

`?` is a tight postfix operator, like a call — with one rule for pipelines,
see [Error Propagation](#error-propagation-).

silt has **no postfix bracket indexing** (`xs[i]`). The parser rejects it
with `postfix indexing is not supported; use list.get(xs, i), map.get(m, k), or string.slice(s, i, i + 1)`.
Use the explicit module function for the collection you have:
`list.get(xs, i)`, `map.get(m, k)`, `string.slice(s, i, i + 1)`.

## Reading the Table

Higher precedence wins. Given `a + b * c`, `*` (80) binds tighter than `+` (70), so the expression parses as `a + (b * c)`. All infix operators are left-associative, so `a - b - c` parses as `(a - b) - c`.

Unary `-` and `!` have precedence 90 — tighter than `*`, looser than `as`. So `-x * y` is `(-x) * y`, and `-x as Int` parses as `-(x as Int)`.

## Division and Modulo (`/`, `%`)

On Ints, `/` rounds down, toward negative infinity, and `%` is the
modulo that goes with it: its result has the sign of the divisor, so
`a / b * b + a % b` is `a` (unless `a / b * b` itself overflows, as it
can next to the smallest Int).

```silt
println(-7 / 2) -- -4
println(-7 % 2) -- 1
println(7 / -2) -- -4
println(7 % -2) -- -1
println(-6 % 3) -- 0
```

Dividing by zero is a runtime error (`division by zero`, `modulo by
zero`), and so is the one quotient that is no Int,
`-9223372036854775808 / -1` (`integer overflow`);
`-9223372036854775808 % -1` is `0`. On Floats, `/` is exact division
and `%` takes the sign of the divisor too: `-7.5 % 2.0` is `0.5`.

## Error Propagation (`?`)

`?` is a postfix operator: `expr?`. It unwraps `Result` or `Option`, propagating `Err` / `None` out of the surrounding function.

`?` binds tightly, like a call: it applies to the operand right before it. The one exception is a pipeline: a `?` that ends a pipeline applies to the whole pipeline.

```silt
let _ = int.parse(a)? + int.parse(b)? -- (int.parse(a)?) + (int.parse(b)?)
let _ = -x? -- -(x?)
let _ = a == b? -- a == (b?)
let _ = x |> f |> g? -- (x |> f |> g)?   -- the whole pipeline
let _ = x |> f? |> g -- (x |> f)? |> g   -- the pipeline so far
let _ = x |> f? + 1 -- (x |> f)? + 1    -- infix after ? uses the unwrapped value
let _ = a |> (f?) -- parentheses keep ? on the stage
```

An infix operator after a `?` that ends a pipeline applies to the unwrapped
pipeline: `x |> f? + 1` is `(x |> f)? + 1`, and `x |> f? * 3 |> g` is
`((x |> f)? * 3) |> g`.

To unwrap the result of an infix expression, parenthesise it: `(a + b)?`.

See [Error Handling](error-handling.md) for the full semantics.

## Pipe (`|>`)

`|>` inserts the left value as the **first argument** of the call on the right:

```silt
-- these are equivalent:
let a = list.map(xs, { n -> n * 2 })
let b = xs |> list.map { n -> n * 2 }
```

Pipe binds tighter than comparison and boolean operators, so `x |> f == y` parses as `(x |> f) == y`. It binds looser than range, so `1..10 |> list.sum` works without parentheses.

## Newline Sensitivity

Statements are separated by newlines: each statement, and each top-level declaration, starts on its own line (or ends at the closing `}` of its block). Two statements on one line are a parse error:

```silt
let a = 1 let b = 2          -- error: expected a newline before 'let'
let total = price quantity   -- error: expected a newline before 'quantity'
```

A newline ends a statement unless the next line continues it, and the rules for that depend on the operator:

**Infix operators cross newlines:**

```silt
let total = a
  * b             -- OK: * never unary, unambiguous
  * c

items
  |> list.filter { n -> n > 0 }
  |> list.map { n -> n * n }
```

**`+` and `-` do not cross newlines** (`-` is ambiguous with unary negation
`-x`; silt has no unary plus, but the newline rule treats `+` and `-`
symmetrically):

```silt
let x = 10 +
  20              -- OK: + at end of line

let y = 10
  + 20            -- NOT a continuation — `y = 10`, then the `+ 20` line is a
                  -- parse error (silt has no unary plus)

let z = 10
  - 20            -- NOT a continuation — `z = 10`, then `-20` is a new
                  -- statement, and an error: its value is unused
println(z)
```

**Postfix operators do not cross newlines.** Call, `?`, and trailing closure must appear on the same line as their operand:

```silt
let n = parse(input)?       -- OK

let n = parse(input)
  ?                         -- NOT a ?-propagation; the lone `?` line is a
                            -- parse error
```

```silt
let ys = xs |> list.map { x -> x + 1 } -- OK

let zs = xs |> list.map
  { x -> x + 1 }                 -- NOT a trailing closure
```

Put the continuation operator at the **end** of the previous line, not the start of the next.

## Unary Operators

| Operator | Applies to | Example              |
|----------|-----------|----------------------|
| `-x`     | numeric   | `-42`, `-x * y`      |
| `!x`     | `Bool`    | `!done`, `!(a == b)` |

Both have precedence 90 — tighter than any binary arithmetic, looser than `as`, call, or field access.

## Range (`..`)

`a..b` is an inclusive range from `a` to `b`. It has type `List(Int)`: a
range is a list, and works anywhere a list does:

```silt
println(1..100 |> list.sum)       -- 5050
(1..n) |> list.each { i -> ... }
let xs: List(Int) = 1..10
```

Ranges are lazy: a range holds its two ends and no element, so
`1..1000000` is cheap, and so are its length, its last element, its tail
and `list.contains`. In every other respect it is the list of its
elements: `println(1..3)` prints `[1, 2, 3]`, and `1..3 == [1, 2, 3]`.
What needs every element at once (printing the range, `list.reverse`,
`json.stringify`, a postgres parameter) is a runtime error for a range
of more than 10,000,000 elements. A range holds at most as many
elements as an `Int` counts (9,223,372,036,854,775,807): one of more,
like `0..9223372036854775807`, is a runtime error where it is made, so
the length of every list and the index of every element is an `Int`.
Where silt runs with 32-bit addresses (the playground), a list holds at
most 4,294,967,295 elements, and the error names that limit.

Range binds tighter than `|>` so `1..10 |> list.sum` needs no parens, and looser than arithmetic so `a+1..b-1` works.

## Type Ascription (`as`)

`expr as Type` constrains the type of an expression. Used mainly to
disambiguate polymorphic literals where inference cannot pick a concrete
type from context:

```silt
let xs = [] as List(Int)
let rows = [[]] as List(List(Int))
```

`as` is a compile-time *assertion*, not a coercion: it only succeeds when
the expression already has the named type. A type variable in the type
is read as in a `let` annotation: `({ x -> x } as Fn(a) -> a)` is of
every type `a`, and `({ x -> x + 1 } as Fn(a) -> a)` is refused. There is no implicit numeric
conversion — `42 as Float` is rejected with `type mismatch: expected
Float, got Int`. Convert numbers explicitly with `Float.from_int(42)` or
`float.to_int(x)`.

## Field Access and Record Update (`.`)

`.` has the highest precedence of any operator. It is used for:

- **Field access:** `user.name`
- **Record update:** `user.{ age: 31 }` produces a new record with `age` replaced;
  `user.{ age }` is `user.{ age: age }`

Tuples have no postfix index operator — destructure them with a `match`
pattern instead, e.g. `match pair { (a, b) -> ... }`. See
[Pattern Matching](pattern-matching.md#tuple-patterns).

```silt
let bob = User { name: "bob", age: 30 }
let older = bob.{ age: bob.age + 1 }
```

An update needs to know its record's type: in a function whose parameter
has no annotation and that nothing else decides, annotate it
(`fn older(u: User) { u.{ age: u.age + 1 } }`).

## See Also

- [Bindings and Functions](bindings-and-functions.md) — where operators appear in expression position
- [Pattern Matching](pattern-matching.md) — guard expressions use the same operators
- [Error Handling](error-handling.md) — full `?` semantics and `Result` / `Option`
- [Types](types.md) — finite `Float` and the arithmetic errors
- [Design Decisions](design-decisions.md) — rationale for `?` precedence and overflow behaviour
