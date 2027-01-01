# Every `where` on a collection's rows takes `not`, and one function reads them

Superseded in part by [reminders-take-where](reminders-take-where.md): a reminder takes `where` too.

Date: 2026-12-25. Related: [collection-views](collection-views.md), [collection-primitives](collection-primitives.md),
[live-computed-fields](live-computed-fields.md), [research-per-row](research-per-row.md),
[ical-feeds](ical-feeds.md), [list-where-all](list-where-all.md).

A layout's `where` condition is `{field, equals, not?}`. The conditions a collection declares looked the same and
were said to compare the same, but had no `not`: a view, a `count` or `rollup`, a filler's `for_each` and `keep`, a
calendar feed, and an action's `where` and `reset_when`. A `not: true` written there was dropped without a word, so
the rows were the opposite of the ones asked for, also in an action that deletes them. The way round it was a helper
field computed only to be tested: the shopping kit's `web` is `!entity.taste_key`. Views, computed fields, fillers
and calendar feeds each had their own copy of the code that reads conditions.

Decision:

- **`not: true` on any of them** inverts the condition: the rows whose field, as text, doesn't equal `equals`. An
  empty field doesn't equal a value, so it is kept. Where a blank `equals` is allowed (views, `for_each`, `keep`,
  calendar feeds), `{equals: "", not: true}` is the rows whose field is set. An action's condition has `empty` for
  that, and refuses `not` beside it; one compared with a parameter left out matches no row, with `not` too, so a
  delete never takes every row for want of a parameter.
- **A `not` that isn't true or false is refused.**
- **One reader**, `model::parse_conditions`, for the four that share `Condition`, and one writer,
  `model::conditions_json`, so what `describe_collection` answers can be given back. An action's conditions stay
  their own type, because their `equals` may be a parameter. All take at most 10 conditions (a filler's limit; the
  others had 8), except a calendar feed's, which has no limit: its spec is read again at every render, and one
  already published must keep working.

Stored definitions need no migration: `not` is left out while false, and one without it reads as before. A server
from before this reads a stored `not` as absent, so rolling back past it needs those conditions changed first.

A calendar feed's spec is stored as given, so one that already had a `not` starts to follow it.

Not done: `older_than`, the layout's other condition. A view has `date` for a window of days, and the others are
worked out when rows change, not as time passes, so a condition on the clock would go stale. A reminder's `unless`
stays: it is one condition that holds a notification back, not a filter on rows.
