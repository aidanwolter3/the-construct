# A reminder takes `where`, the conditions the rest of a collection takes

Date: 2027-01-01. Related: [collection-reminders](collection-reminders.md),
[collection-where-not](collection-where-not.md), [alerts-take-where](alerts-take-where.md),
[reminders-take-datetimes](reminders-take-datetimes.md).

Everything else that picks a collection's rows (a view, a `count` or rollup, a filler, a calendar feed, an action, an
alert) takes `where: {field, equals, not?}` or a list of them. A reminder took only `unless`, one field equal to one
value. The decisions above kept it so because one condition was enough to hold a notification back. It wasn't: a real
pod's workouts should remind only when they are neither done nor optional, so the collection has a computed field
(`entity.done ? false : entity.optional ? false : true`) that nothing reads but its two reminders' `unless`.

Decision:

- **A reminder has `where`**, read by `model::parse_conditions` and compared as a view's: every condition must match
  when the reminder is due, at most 10. That pod's is `[{field: "done", equals: false}, {field: "optional", equals:
  false}]`. `null` on `update_reminder` clears it; left out, it stays.
- **A field a condition reads can't be removed** while the reminder is there, as with its other fields.
- **`unless` stays, as the older name of one condition with `not`.** It is still accepted, stored and described as it
  was given, and holds a notification back beside `where`. The guide and the tools show `where`. It isn't rewritten
  into `where` when stored: a server from before this would ignore that, and remind about rows already done.

Stored definitions need no migration: `where` is left out while empty, and a reminder without it reads as before. A
server from before this ignores a stored `where`, so rolling back past it would notify for more rows; change those
reminders first. No pod's definitions are rewritten; a helper field like the one above stays until its owner's agent
replaces it.
