# Layouts are measured node by node: agents read big ones in parts, and writes warn past a budget

Date: 2026-11-30. Related: [content-addressed-construct](content-addressed-construct.md),
[edit-groups](edit-groups.md), [anticipate](anticipate.md).

On 2026-11-28 Anticipate's Build run was blocked: `get_layout home` answered about 60,000 characters (the stored
layout about 53,000, expanded about 79,000), more than its session could read, and it had no file to read it from
instead. Home had grown that large with nothing saying so. An agent changing one branch of a screen needs a few
nodes, not the whole tree; and a layout that big is a component (or a layout) waiting to be extracted.

**Decision.**

- **One count.** `pod_core::layout_size` measures a layout's node tree once: for every node (an object whose
  `type` is a node type, or a `ref`), its JSON pointer from the layout's node, type, name (`id`, `tag`, the
  `component` it uses or the name it references), characters of its subtree as compact JSON (what an agent
  reads, decision of PR #599), nodes directly below it and levels below it. Reads and warnings both take it,
  so they can't disagree.
- **Partial reads, additive.** `get_layout` still answers the whole layout by default, now with `chars`.
  `outline: true` answers the nodes down to `depth` (default 3, at most 300 nodes) with their sizes instead of
  the layout and history; `pointer` answers one subtree as `node` (or with `outline`, its outline). Paths are
  those of the stored node, so they are the paths of `update_layout`'s `json_patch`: an agent outlines, reads the
  branch it changes and patches it. With `expanded: true` they address the expanded tree instead (to read, not
  to patch). `render_layout_preview` and `dispatch_virtual_interaction` take `within` (a node id) to list only
  that node and what is inside it; `walk_journey` takes `brief` to answer only what failed.
- **Budgets warn, never refuse.** `create_layout`, `update_layout`, `validate_layout` and `stage_edit_group`
  warn when a layout's stored node is over 15,000 characters, or one node's subtree is over 5,000, naming up to
  five heaviest subtrees by path and size (a node with an over-budget node inside gives way to it, so the warning
  names what to extract, not the page around it) and suggesting a component. The write is made: a refusal would
  break every pod already over. The budgets are constants in `layout_size` (`LAYOUT_BUDGET_CHARS`,
  `NODE_BUDGET_CHARS`), to tune in one place; `list_layouts` answers them as `budget`.
- **Sizes in the list.** `list_layouts` gives each layout `chars` (as written) and `expanded_chars` (as clients
  get it) beside `bytes` (the stored object).

**Not yet.** Components (`define_component`, `update_component`) aren't measured against a budget; the
`refetch` warning still covers what a write costs devices.
