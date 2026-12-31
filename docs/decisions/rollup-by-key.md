# A rollup finds its rows by a ref or by a key, and a count is one of them

Date: 2026-12-31. Related: [collection-primitives](collection-primitives.md),
[live-computed-fields](live-computed-fields.md), [collection-lookups](collection-lookups.md),
[range-filler](range-filler.md).

A field can read other rows by a ref (`via`) or by a value both have (`from` and `key`). A `lookup` took either. A
`rollup`, which adds up, lists or tests rows, took only a ref, and a `count` only a key, with its own copy of the code
that groups rows. So a sum or a list over rows that share a name, a week or a date needed a ref added to them and
kept filled. A real pod's table of finished weeks had one: 22 rollups went through a ref column on the sessions that
only repeated the week's name, which both collections already had.

Decision:

- **A `rollup` takes `from` and `key` instead of `via`**: the live rows of `collection` whose `key` equals this row's
  `from`, matched as a `count` matches them (ignoring case and spacing; a datetime key by the day it falls on). An
  empty `from` matches no row. Giving `via` too is refused. Every op, `where` and the types of the answer are the
  same in both forms, and so is staying live.
- **A `count` is that rollup with `op: "count"`.** It keeps its name, its form in definitions and its answers; one
  function now groups the rows of both.

Prefer a ref where rows belong to one another: it survives a rename and can't be mistyped. A key fits rows that only
share a value.

No migration: a stored rollup without `from` reads as before, and `from` is left out of the ones that have none. A
server from before this ignores a stored `from` and finds no rows for it, so rolling back past it needs those fields
changed first. Server only: clients get computed values, not how they were computed.

Not done: rewriting the refs pods added for this; they keep working.
