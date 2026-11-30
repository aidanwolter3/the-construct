# A screen slides in laid out to what it shows; the rest is laid out after its slide

Date: 2026-11-30. Related: [prepare-after-a-still-touch](prepare-after-a-still-touch.md),
[hold-changes-during-transitions](hold-changes-during-transitions.md),
[held-local-sets-and-list-item-reuse](held-local-sets-and-list-item-reuse.md).

On a phone, tapping Tasks in Settings paused before the screen slid in. Tasks is about 70 rows (5,000 points). A
layout or screen opening is laid out on the slide's first frame, every list item of it, and the slides wait for
that (`hold_slides`) so they don't jump ahead. The wait is the pause. Laying out 70 such rows cold (their text not
yet shaped) took 16–17 ms on a desktop core and 18 rows took about 4.5 ms; a phone is several times slower. A tap
lifted within about 30 ms, the usual tap, gets no head start from preparing on a still touch (decision
`prepare-after-a-still-touch`).

Considered:

- **A. Start the slide at once and lay the screen out on another thread.** The slide's first frames would show a
  blank or half-drawn screen. Rejected: what slides in should be finished.
- **B. Lay out only the rows in view, and the rest as the user scrolls** (a lazy list, as Android's
  `RecyclerView` or Compose's `LazyColumn`). It also helps scrolling long lists, but scrolling then lays out on the
  way, scroll extents and anchors become estimates, and every scroll-position feature (anchors, `follow_end`,
  sticky headers, the thumb) has to learn about rows that aren't there.
- **C. Lay out a first screenful to slide in, and the rest on the first frame after the slide.** Taken.

Decision: **a layout or screen about to slide in is laid out to what it shows; the rest is laid out on the first
frame after its slide.**

- `SceneBuilder::relayout_first` builds the lists inside scrolling views (`core://List` under a `core://Scroll`,
  not a deck) only while a budget of items lasts (group headers count too), and notes each view that held a list
  it cut short. It starts from one item per 48 points of the viewport's height, at least 8. If a view's content
  doesn't reach half a view below what it shows (its scroll offset, then its height and half again), it doubles
  the budget and lays out again over that frame, so the items already built are reused (decision
  `held-local-sets-and-list-item-reuse`) and only new ones are built. A list cut short leaves out its trailing
  cell. Lists outside scrolling views, and in an inline layout of fixed height, are laid out whole.
- The session lays an entry out this way while it is sliding in (`Session::sliding_in`: slides on, not the
  bottom entry, not closing) and marks it `partial` when something was left out. A screen prepared on a still
  touch is laid out the same way, so preparing is cheaper too.
- On the first frame after the slide, a `partial` entry is laid out again with `relayout` over its first
  screenful, which builds only the items it left out. `Session::animating` stays true while an entry is
  `partial`, so the window draws that frame. It is the same frame that applies changes held during the slide
  (decision `hold-changes-during-transitions`); nothing moves on it.

Found on the way: naming a node's type (`UiNode::type_tag`, read for every node with a semantic id, such as a
`core://Scroll` or a `core://List`) serialized the node's whole subtree to JSON to read its `"type"`. That cost a
copy of the page per outer node on every layout, and on a deep page it ran out of stack inside the layout's stack
guard (the simulator's desktop panels scenario did once this change made a layout frame slightly larger). It now
reads the tag alone (`protocol::type_tag`): serde writes an internally tagged enum's tag first, and the serializer
stops there.

Measured on a desktop core (release, cold text): 70 rows 16–17 ms whole, about 4.5 ms first screenful (18 rows),
then 10–13 ms for the rest after the slide; 150 rows 30 ms whole, about 3 ms first, 23 ms after.

Not yet: during the slide a fling could reach the end of the first screenful (the slide lasts 280 ms; the rest
comes right after it). The frame after the slide takes the time the rest takes, so a scroll that starts on exactly
that frame can drop one. Laying out lazily as one scrolls (B) would also help very long lists on screens that are
already open. The numbers need checking on a phone (`perf`: `layouts` and `slow` on opening Tasks).
