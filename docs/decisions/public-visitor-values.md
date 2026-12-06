# A public page keeps a visitor's own taps in their browser

Date: 2026-12-06. Related: [public-web-links](public-web-links.md),
[public-links-share-the-closure](public-links-share-the-closure.md), [design-doc-and-lessons](design-doc-and-lessons.md).

A public link's page keeps `action.local.set`, so a visitor can mark things on their own copy: the course "Inside
The Construct" has a "Mark read" on each lesson, and the list shows a ✓ while `$item.read`. The values lived only in
the page's in-memory `Session`, so a reload or a later visit lost them (issue #501). Keeping them on the pod was
considered and not done: a public page has no pod session and no visitor identity, and its copy is read-only.

Decision: the web client keeps them in the visitor's browser.

- **What:** every `Effect::LocalSet` on a public page, its entity URI, field and value, except the device's own
  data (`protocol::is_device_owned`), which a layout can't set anyway. Rows' fields and the page's own `local://`
  entities both count.
- **Where:** `localStorage`, under `construct.visitor:<link path>` (`/s/pub-…` or `/<handle>/<slug>`), as
  `[[uri, field, value], …]`. Each link has its own; a site's page (decision `site-origins`) keeps them on the
  site's origin.
- **When:** written after each set; read when the page opens, before its first frame and before a row named in the
  address opens. The copy is drawn once per visit, so there is no refresh to apply them after.
- **Limits:** at most 32 KiB per link; past it the oldest sets go first. On opening, a row the copy no longer holds
  is dropped from storage and not put back. Anything stored that doesn't read is ignored.
- **Blocked storage** (some private windows, a frame that refuses it): nothing is kept and nothing fails.
- **Clearing** is the layout's choice: a button that sets the field back to its default.
- The pure part, `construct_render::public::VisitorValues`, is unit-tested; `scripts/web_e2e.sh` sets a field on a
  public page, reloads, and sees it again.
