# Trouble only the owner can fix is said once per sandbox, and holds its schedules

Date: 2026-12-06. Related: [agents-cap-v3](agents-cap-v3.md), [chained-schedules](chained-schedules.md),
[notification-owner](notification-owner.md).

On Dec 5 the Claude login on the owner's `personal` Sprite stopped working. Every scheduled run there (four that
morning) started, failed its first turn with `authentication_failed`, waited for a reply and parked: four "Needs
you" notifications and "4 needs you" on the summary, though answering any of them could not help and nothing said
what to do. Two days before, an API workspace's spend limit did the same to the Anticipate runs, as failed and lost
runs and their warnings. Each failure looked like its own problem; it was one problem, and only the owner could fix it.

Considered: retrying (the runner already retries a start; a refused login fails every time); a preflight in the
runner that checks `claude auth status` before each run (worth having, and the runner's to do, but a run that fails
at its first turn already tells us as much, and the pod's warning is still needed); pausing the schedules (a pause is
the owner's switch, and nothing would turn them back on when the login is fixed); a long-lived token instead of the
login (a new secret, the owner's choice, out of the pod's reach).

Decision:

- **Read from the mirror.** A run that went wrong (stopped waiting for you, or ended failed, blocked, lost, didn't
  start, timed out or expired) whose text says its sign-in was refused or a usage or spend limit was reached is
  trouble of that kind on its workspace. The workspace's runs of the last 7 days are walked newest first: such
  failures make a streak; the newest run that got as far as Claude working ends it. No new state is stored: it clears
  on its own when a run gets through.
- **Said once.** `agents:status` carries the trouble (`trouble`, `trouble_text`, `trouble_detail`, `trouble_steps`,
  `trouble_schedule`, `can_try_again`), and the Agents layout shows it as a banner with the steps and **Try again**
  (Run now of a schedule the failed runs were for). The runs it covers leave `needs_you_count` and send no
  notification of their own; one "Runner warnings" notification per streak replaces them. The timer finds a standing
  trouble again every pass but hands its warning on once per server run (it remembers the keys it handed on), because
  handing a warning on looks up its owner layout by materializing every layout of the pod: done every pass, that
  starved the 1-CPU staging machine until Fly's health checks failed.
- **Held, then tried.** A time due on a workspace in trouble is recorded `held` and not sent. One is let through once
  the newest failure is 3 hours old and nothing there is on its way, so a fix the owner makes without tapping Try
  again is noticed within a few hours, and a limit that resets is too.

No new node, intent or field type: the banner uses `core:callout`, a Conditional and an optimistic mutation, so no
client build. The runner's own preflight for the login stays a runner change (Foreman).
