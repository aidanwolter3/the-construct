# A computed field's expression may be a constant

Date: 2026-12-30. Related: [collection-computed-fields](collection-computed-fields.md),
[expr-equality](expr-equality.md), [merged-lists](merged-lists.md).

An `expr` that read no field was refused ("computed from no field"), as a likely mistake. It is a thing definitions
need: a row's kind for a list that merges several collections, one key that every row shares for a count to match, or
what a list of kinds falls back to when no rule matches. On a real pod six fields in six collections got there with a
test whose two answers are the same: `entity.id ? "reminder" : "reminder"`, `entity.date ? "yes" : "yes"`,
`[<lookup>, {"kind": "expr", "expr": "entity.name ? \"Ahead\" : \"Ahead\""}]`.

Decision: the refusal is gone. An expression may be any the language parses, `"reminder"` included.

- **It is computed when the other expressions are**: for every row when the definition starts to compute it or
  changes it, on a create that leaves the field empty, and on a write that clears it.
- **A value set by hand stays** until it is cleared or recomputed (`recompute_field`): a constant reads no field, so
  no other write computes it again.
- A lookup, count, model or subject still names the fields it reads.

A `default` gives every row one value too, for a field that is nothing else, but it is no kind of `compute`, so it
couldn't be written where a list of kinds is.

Stored definitions need no migration, and the workarounds keep working. A server from before this evaluates a stored
constant as this one does, but refuses the next change of its collection, so change those fields before rolling back.
