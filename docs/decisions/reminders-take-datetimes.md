# A reminder takes a datetime field, and notifies at its time

Date: 2026-12-29. Related: [collection-reminders](collection-reminders.md), [collection-views](collection-views.md),
[ical-feeds](ical-feeds.md), [alerts-take-where](alerts-take-where.md).

Everything else in a collection that reads a date (a view, an alert's days, a filler's `upcoming`, a calendar feed)
takes a `date` or a `datetime` field. A reminder took only a `date`, at one time of day written in the definition. A
list whose rows each have their own time couldn't notify at it: a real pod's reminders had a computed `due` datetime,
and beside it five computed date fields, one per part of the day, with five reminders (the most a collection may have)
at 08:00, 09:00, 12:00, 17:00 and 20:00, so a 3 PM reminder came at noon and showed as five channels in the settings.

Decision:

- **`field` is a `date` or a `datetime`.** A datetime notifies at the time in the value: on its own offset when it has
  one, else on the wall clock of the pod's time zone.
- **`at` is for a value with no time**: every `date`, and a `datetime` that holds only a date. It is not an override.
- **A time that passed before the reminder was added never notifies.** A date still counts from the day the reminder
  was added, as before.
- "Once per value" is unchanged: `collections_reminders_sent` records the value as stored, so a row moved to another
  time notifies again.

Reminders on dates behave as before and stored definitions need no migration. A pod with a workaround like the one
above keeps it until its definition is changed; nothing rewrites it. A server from before this reads a reminder on a
datetime as one on its day, or skips it, so change those reminders before rolling back.

Not done: a reminder some time before the value ("an hour before").
