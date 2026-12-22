---
title: "set"
section: "Standard Library"
order: 5
---

# set

Functions for working with immutable, ordered sets (`Set(a)`). Sets use `#[...]`
literal syntax and contain unique values; `#[]` is the empty set, as `#{}` is the
empty map.

## Summary

| Function | Signature | Description |
|----------|-----------|-------------|
| `all` | `(Set(a), Fn(a) -> Bool) -> Bool` | True if predicate holds for every element |
| `any` | `(Set(a), Fn(a) -> Bool) -> Bool` | True if predicate holds for at least one element |
| `contains` | `(Set(a), a) -> Bool where a: Hash` | Check membership |
| `difference` | `(Set(a), Set(a)) -> Set(a)` | Elements in first but not second |
| `each` | `(Set(a), Fn(a) -> ()) -> ()` | Iterate over all elements |
| `filter` | `(Set(a), Fn(a) -> Bool) -> Set(a)` | Keep elements matching predicate |
| `first` | `(Set(a)) -> Option(a)` | The least element |
| `fold` | `(Set(a), b, Fn(b, a) -> b) -> b` | Reduce to a single value |
| `from_list` | `(List(a)) -> Set(a) where a: Hash` | Create set from list |
| `insert` | `(Set(a), a) -> Set(a) where a: Hash` | Add an element |
| `intersection` | `(Set(a), Set(a)) -> Set(a)` | Elements in both sets |
| `is_empty` | `(Set(a)) -> Bool` | True if the set has no elements |
| `is_subset` | `(Set(a), Set(a)) -> Bool` | True if first is subset of second |
| `last` | `(Set(a)) -> Option(a)` | The greatest element |
| `length` | `(Set(a)) -> Int` | Number of elements |
| `map` | `(Set(a), Fn(a) -> b) -> Set(b) where b: Hash` | Transform each element |
| `remove` | `(Set(a), a) -> Set(a) where a: Hash` | Remove an element |
| `symmetric_difference` | `(Set(a), Set(a)) -> Set(a)` | Elements in exactly one of the two sets |
| `to_list` | `(Set(a)) -> List(a)` | Convert set to sorted list |
| `union` | `(Set(a), Set(a)) -> Set(a)` | Combine all elements |


## `set.all`

```
set.all(s: Set(a), f: Fn(a) -> Bool) -> Bool
```

Returns `true` if `f` returns `true` for every element, in sorted order.
Stops at the first `false`. An empty set gives `true`.

```silt
import set

fn main() {
  println(set.all(#[2, 4, 6]) { x -> x % 2 == 0 }) -- true
  println(set.all(#[]) { x -> false }) -- true
}
```


## `set.any`

```
set.any(s: Set(a), f: Fn(a) -> Bool) -> Bool
```

Returns `true` if `f` returns `true` for at least one element, in sorted
order. Stops at the first `true`. An empty set gives `false`.

```silt
import set

fn main() {
  println(set.any(#[1, 3, 4]) { x -> x % 2 == 0 }) -- true
  println(set.any(#[]) { x -> true }) -- false
}
```


## `set.contains`

```
set.contains(s: Set(a), elem: a) -> Bool where a: Hash
```

Returns `true` if `elem` is in the set.

```silt
import set

fn main() {
  let s = #[1, 2, 3]
  println(set.contains(s, 2)) -- true
  println(set.contains(s, 5)) -- false
}
```


## `set.difference`

```
set.difference(a: Set(a), b: Set(a)) -> Set(a)
```

Returns elements that are in `a` but not in `b`.

```silt
import set

fn main() {
  let diff = set.difference(#[1, 2, 3], #[2, 3, 4])
  println(set.to_list(diff)) -- [1]
}
```


## `set.each`

```
set.each(s: Set(a), f: Fn(a) -> ()) -> ()
```

Calls `f` for every element. Used for side effects.

```silt
import set

fn main() {
  set.each(#[1, 2, 3]) { x -> println(x) }
}
```


## `set.filter`

```
set.filter(s: Set(a), f: Fn(a) -> Bool) -> Set(a)
```

Returns a new set containing only elements for which `f` returns `true`.

```silt
import set

fn main() {
  let evens = set.filter(#[1, 2, 3, 4]) { x -> x % 2 == 0 }
  println(set.to_list(evens)) -- [2, 4]
}
```


## `set.first`

```
set.first(s: Set(a)) -> Option(a)
```

Returns `Some` of the least element, the first in the set's order, or `None`
if the set is empty. It does not go through the set: with `set.remove`, a set
is a queue that gives its least element first, however many it holds.

```silt
import set

fn drain(queue) {
  match set.first(queue) {
    Some((minute, what)) -> {
      println("{minute}: {what}")
      drain(set.remove(queue, (minute, what)))
    }
    None -> return println("done")
  }
}

fn main() {
  drain(#[(30, "stir"), (5, "boil"), (12, "salt")])
  -- 5: boil
  -- 12: salt
  -- 30: stir
  -- done
}
```


## `set.fold`

```
set.fold(s: Set(a), init: b, f: Fn(b, a) -> b) -> b
```

Reduces the set to a single value. Iteration order is sorted.

```silt
import set

fn main() {
  let sum = set.fold(#[1, 2, 3], 0) { acc, x -> acc + x }
  println(sum) -- 6
}
```


## `set.from_list`

```
set.from_list(xs: List(a)) -> Set(a) where a: Hash
```

Creates a set from a list, removing duplicates.

```silt
import set

fn main() {
  let s = set.from_list([1, 2, 2, 3])
  println(set.length(s)) -- 3
}
```


## `set.insert`

```
set.insert(s: Set(a), elem: a) -> Set(a) where a: Hash
```

Returns a new set with `elem` added. No-op if already present.

```silt
import set

fn main() {
  let s = set.insert(#[1, 2], 3)
  println(set.to_list(s)) -- [1, 2, 3]
}
```


## `set.intersection`

```
set.intersection(a: Set(a), b: Set(a)) -> Set(a)
```

Returns elements that are in both `a` and `b`.

```silt
import set

fn main() {
  let common = set.intersection(#[1, 2, 3], #[2, 3, 4])
  println(set.to_list(common)) -- [2, 3]
}
```


## `set.is_empty`

```
set.is_empty(s: Set(a)) -> Bool
```

Returns `true` if the set has no elements.

```silt
import set

fn main() {
  println(set.is_empty(#[])) -- true
  println(set.is_empty(#[1, 2])) -- false
}
```


## `set.is_subset`

```
set.is_subset(a: Set(a), b: Set(a)) -> Bool
```

Returns `true` if every element of `a` is also in `b`.

```silt
import set

fn main() {
  println(set.is_subset(#[1, 2], #[1, 2, 3])) -- true
  println(set.is_subset(#[1, 4], #[1, 2, 3])) -- false
}
```


## `set.last`

```
set.last(s: Set(a)) -> Option(a)
```

Returns `Some` of the greatest element, the last in the set's order, or `None`
if the set is empty. Like `set.first`, it does not go through the set.

```silt
import set

fn main() {
  println(set.last(#[3, 1, 2])) -- Some(3)
  println(set.last(#[])) -- None
}
```


## `set.length`

```
set.length(s: Set(a)) -> Int
```

Returns the number of elements in the set.

```silt
import set

fn main() {
  println(set.length(#[1, 2, 3])) -- 3
}
```


## `set.map`

```
set.map(s: Set(a), f: Fn(a) -> b) -> Set(b) where b: Hash
```

Returns a new set with `f` applied to each element. The result set may be
smaller if `f` maps distinct elements to the same value.

```silt
import set

fn main() {
  let scaled = set.map(#[1, 2, 3]) { x -> x * 10 }
  println(set.to_list(scaled)) -- [10, 20, 30]
}
```


## `set.remove`

```
set.remove(s: Set(a), elem: a) -> Set(a) where a: Hash
```

Returns a new set with `elem` removed. No-op if not present.

```silt
import set

fn main() {
  let s = set.remove(#[1, 2, 3], 2)
  println(set.to_list(s)) -- [1, 3]
}
```


## `set.symmetric_difference`

```
set.symmetric_difference(a: Set(a), b: Set(a)) -> Set(a)
```

Returns elements that are in exactly one of `a` or `b` — equivalent to
`(a - b) ∪ (b - a)`.

```silt
import set

fn main() {
  let diff = set.symmetric_difference(#[1, 2, 3], #[2, 3, 4])
  println(set.to_list(diff)) -- [1, 4]
}
```


## `set.to_list`

```
set.to_list(s: Set(a)) -> List(a)
```

Converts the set to a sorted list.

```silt
import set

fn main() {
  let xs = set.to_list(#[3, 1, 2])
  println(xs) -- [1, 2, 3]
}
```


## `set.union`

```
set.union(a: Set(a), b: Set(a)) -> Set(a)
```

Returns a set containing all elements from both `a` and `b`.

```silt
import set

fn main() {
  let combined = set.union(#[1, 2], #[2, 3])
  println(set.to_list(combined)) -- [1, 2, 3]
}
```
