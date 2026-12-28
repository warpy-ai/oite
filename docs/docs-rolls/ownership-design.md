---
sidebar_position: 4
title: Ownership Design (proposal)
description: Proposed memory model for Oite - no garbage collector, ownership inferred by default and stated explicitly in TypeScript syntax when wanted.
keywords: [ownership, no gc, reference counting, Weak, Ref, MutRef, Owned, memory model, proposal]
---

# Ownership design (proposal)

**Status: proposed. Nothing on this page is implemented.** What `oitec` does
today is on the [Memory model](memory-model.md) page. This page is the target
for [#123](https://github.com/warpy-ai/oite/issues/123) (memory is never freed)
and feeds the specification in [#135](https://github.com/warpy-ai/oite/issues/135).

## Rules that do not change

1. **Oite has no garbage collector.** No tracing, no mark-sweep, no heap scan,
   no collector pause. An object is freed at a point the compiler chose.
2. **Every file is valid TypeScript (or JavaScript).** Ownership is written
   with types and ordinary expressions, never with new tokens such as `&` or
   `<'a>`.
3. **Plain JS and TS run unchanged.** The long-term goal is to compile and run
   Node.js, JS and TS natively, and that code has no ownership annotations.

## One model, two modes

| Mode | Who decides | Used for |
| ---- | ----------- | -------- |
| Implicit | The compiler infers it from how a value is used | Unannotated JS and TS |
| Explicit | The programmer states it with types | Hot paths, libraries, anything that must not pay for sharing |

Both modes produce the same thing: each heap value is freed when its last
holder goes away.

## Implicit mode

For each heap value the compiler picks the cheapest strategy it can prove:

1. **Single owner.** One variable holds the value for its whole life. The
   compiler inserts a plain free at the last use or scope end. No counter.
2. **Stack.** The value does not escape its function. It lives in the frame
   (escape analysis). No allocation at all.
3. **Shared.** Several holders may outlive each other: a cache entry, a
   closure capture, an array element that is also a variable. The value gets a
   reference count. The compiler inserts the increments and decrements, and
   the value is freed when the count reaches zero.

Reference counting is not a garbage collector: nothing scans the heap, and a
value dies at a known point. Its cost is that **cycles are not reclaimed**
(A points at B, B points at A). Break a cycle with `Weak<T>`.

## Explicit mode

| Syntax | Meaning |
| ------ | ------- |
| `Owned<T>` | The one owner. Freed when it goes out of scope or is moved. |
| `Ref<T>` | A read-only borrow. Cannot outlive the owner. No count. |
| `MutRef<T>` | An exclusive mutable borrow. No count. |
| `Weak<T>` | A non-owning link that does not keep the value alive. Reads give `T \| undefined`. |
| `move x` | Moves the value out of `x`. `x` is unusable afterwards. |

An explicit annotation is a promise the compiler checks. If it cannot prove a
`Ref<T>` does not outlive its owner, it is an error, not a silent count.
Lifetime parameters are out of scope for the first version.

## What this means for values that look the same

```ts
const user = { name: "a" };   // implicit: starts single-owner
cache.set("u", user);          // now shared -> reference counted
button.onclick = () => log(user); // closure capture, still shared
```

The same program run in explicit mode:

```ts
const user: Owned<User> = { name: "a" };
cache.set("u", user as Ref<User>); // borrow; checked against user's scope
```

## Open questions

- Is `move x` an expression or a statement form? It must stay valid TS.
- Does a closure capture default to borrow, move or share? Proposed: share
  (counted) unless annotated.
- Cycle detection: warn at compile time when a cycle through counted values
  is provable?
- Interaction with `--strict-types`
  ([Types](/docs/types)).
- **The VM.** It frees nothing, and frees are inserted in the IR only the
  native backends compile. Either the VM becomes a development-only
  backend with no frees, or it gets a free list driven by the same pass.
  Undecided; the memory tests for the VM are `#[ignore]` meanwhile.
- **Escaping values.** Everything the pass cannot prove local still lives
  until exit. Reference counting (step 5 below) is what fixes that, and it
  is the next large piece of work, not a refinement of this one.
- **Strings and closures.** String temporaries and captured values are not
  freed yet, and are the largest remaining leak after class instances.

## Plan to implement

1. Regression test: 3M temporaries in a loop with a bounded-RSS check. Fails today (~1.1 GB).
2. Native: lower `Drop` to a real free (`IrOp::Free`, `ot_free`) with a size-class free list in `src/runtime/heap.rs`.
3. VM: free list for heap slots, driven by the same `Drop`.
4. Extend the move check to function bodies so frees are only emitted where ownership is proven.
5. Counted values (`Rc`) and `Weak<T>`.
6. Explicit syntax: `Owned`, `Ref`, `MutRef`, `move`.
