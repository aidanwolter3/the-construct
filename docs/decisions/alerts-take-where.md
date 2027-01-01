# An alert takes `where`, the conditions the rest of a collection takes

Superseded in part by [reminders-take-where](reminders-take-where.md): a reminder takes `where` too.

Date: 2026-12-26. Related: [collection-where-not](collection-where-not.md), [collection-fillers](collection-fillers.md),
[collection-views](collection-views.md), [shopping-kit](shopping-kit.md).

Everything else that picks a collection's rows (a view, a `count`, a filler, a calendar feed, an action) takes
`where: {field, equals, not?}`. An alert took only phrases (`any`, `all`, `none`) searched in text fields, made for
event sites. To notify on a field's value, a collection had to put words in a text field and search for them: the
shopping kit's Price drops alert listed the openings of all three sentences its `deal` field may hold, only to ask
whether `deal` was set, and a fourth sentence would have been missed. A phrase also matches inside a longer value
("stock" in "not in stock"), so an exact choice couldn't be asked for.

Decision:

- **An alert has `where`**, read by `model::parse_conditions` and compared as a view's: every condition must match,
  beside the phrases, filler and days, at most 10. `null` on `update_alert` clears it; left out, it stays.
- **It is part of the alert's summary** ("venue is Main Hall", "deal isn't empty"), and names an alert that has no
  name and no phrases.
- **A field a condition reads can't be removed** while the alert is there, as with its other fields.
- The shopping kit's Price drops is `where: {field: "deal", equals: "", not: true}`. Pods already on the kit keep
  their alert as it is; both match the same rows.

Phrases stay: they search several fields at once, ignoring case and spacing, which conditions don't.

Stored definitions need no migration: `where` is left out while empty, and an alert without it reads as before. A
server from before this ignores a stored `where`, so rolling back past it would notify for more rows; change those
alerts first.

Not done: a reminder's `unless`, for the reason in `collection-where-not`.
