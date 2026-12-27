# Computed fields test for a value: `==`, `!=`, `&&` and `||`

Date: 2026-12-27. Related: [collection-computed-fields](collection-computed-fields.md),
[research-per-row](research-per-row.md), [collection-where-not](collection-where-not.md),
[expr-money](expr-money.md).

An `expr` field could compare two values in order (`<`, `<=`, `>`, `>=`) but not ask whether they are the same, and
had no "and" or "or". Agents building on real pods got there the long way round. A field that depends on a choice was
a ladder of `<=` over its options in alphabetical order (`entity.kind <= "ask" ? "card" : entity.kind <= "fixed" ?
"note" : ...`), which nobody can read, and which goes wrong without a word when an option is added that sorts between
two of them. "Is it the first" was `entity.position - 1 ? false : true`, and "both" was
`entity.clash ? entity.resolved ? false : true : false`.

Decision: the expression language has `==`, `!=`, `&&` and `||`.

- **`==` and `!=` compare as a `where` condition does**: as text, so `5` equals `"5"` and `true` equals `"true"`; an
  empty value equals only empty text, not `0` or `false` (`!entity.x` tests for any of those). Spaces around a value
  don't count and case does, as for `<`. A list has no text, so comparing one is an error, as joining one is.
- **`&&` and `||` answer true or false**, never one of the two values: `c ? a : b` picks values. The second test isn't
  read once the first decides, so `entity.n && entity.n * 2 > 5` is safe.
- **They bind as in other languages**: sums, then comparisons, then `&&`, then `||`, then `? :`. Two values are
  compared at a time, so `a == b == c` is refused, as `a < b < c` is.

The length and depth limits stay. This is the pod's language for computed fields only: `value_expr` in a layout's
actions, which clients evaluate, is unchanged, so no client build is needed.

Every expression that parsed before parses to the same thing. A server from before this can't read a stored
expression that uses the new operators and leaves that field empty when its row is next written, so rolling back past
it needs those fields changed first.

Not done: rewriting the ladders already in pods' definitions; they keep working.
