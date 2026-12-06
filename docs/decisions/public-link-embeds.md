# A public link can be embedded in another website, as a frame sized to its content

Date: 2026-12-06. Related: [public-web-links](public-web-links.md),
[public-links-share-the-closure](public-links-share-the-closure.md), [web-client](web-client.md),
[site-origins](site-origins.md). Issue #365.

Owners want a shared element (a recipe, an event) inside their own website or blog, not only a link to it. Every page
the host served refused to be framed (`frame-ancestors 'none'`, `X-Frame-Options: DENY`), and a public link's page
took a fixed viewport, so a frame couldn't size itself to the content.

Considered:

- **Embeds of any element**, the owner's own: a private element needs the owner's `construct_web` cookie, which is
  `SameSite=Strict` and accepted only from the same site, and browsers block third-party cookies in frames anyway.
  An embed of an unshared element could only ever show a sign-in. Rejected: embeds are of public links only, which
  also keeps "nothing leaves the pod without a review".
- **A script-tag mode** (a `<construct-embed>` element drawing straight into the website's page): our code in other
  sites' pages without a frame's isolation, and no caching gain (browsers partition their cache per top-level site
  either way). Rejected. The owner's own site, listed in `CONSTRUCT_SITE_ORIGINS`, already has `mount.js` (decision
  `site-origins`).
- **A frame of the page as it is**: no way to size it; a fixed-height frame scrolls inside the website. Rejected.

Decision: **`/s/<link>?embed=1` (and `/<handle>/<slug>[/<row>]?embed=1`) is the public link's page for a frame of
another website; it is the only page the host lets another site frame, and it tells the frame's page its height.**

- **Who may frame it**: the embed's CSP is the page's with `frame-ancestors *`, or only the origins the owner set
  (`share_publicly {embed_origins: ["https://blog.example"]}`, at most 10, each `http(s)://host[:port]` with no
  path; `[]` lets any site again; left out, a share keeps the list it had). They are stored on the link's
  `public_copies` row (column `embed_origins`, a JSON list; none: any site; migration
  `public_copies_embed_origins`) and are not part of the review: they only narrow where the reviewed page shows.
  The embed has no `X-Frame-Options` (the host's `security_headers` leaves it off a response whose CSP lets frames).
  Every other page, `/s/<link>` itself and `/web` included, keeps `frame-ancestors 'none'` and `DENY`.
- **The page in embed mode** (`construct-web`, `start_public`, `?embed=1` on the server's own page only; a site's
  `mount.js` page is no embed): no page background or loading text (an error still shows), laid out at the frame's
  width; screens a row opens don't touch history (the website's Back button stays the website's); a vertical wheel
  or swipe scrolls the website (the canvas is `touch-action: pan-y`), sideways ones and pinches stay in the page.
- **Sizing**: after each frame it builds, the page posts `{construct: "size", height}` to its parent when the height
  changed by a point or more: the viewport's height with the top screen's tallest scrolling view at its content's
  height (`Laid::fitted_height`), so the screen shows whole with nothing left to scroll. It is posted to any origin:
  it says only a height. A resize, an image arriving or a screen opened or closed posts again (the page reads its
  copy once, so new rows show, at their height, on the next visit).
- **`/embed.js`** (`crates/construct-web/static/embed.js`, served from the built client, revalidated): finds
  `<iframe data-construct-embed>` elements and sets each one's height from the messages its own frame posts, read
  only from the server it was loaded from.
- **The snippet**: `share_publicly` answers `embed: {snippet, origins}`, the snippet being
  `<iframe src="<url>?embed=1" title="<title>" data-construct-embed loading="lazy" style="width:100%;border:0"></iframe><script src="<server>/embed.js" async></script>`;
  `list_public_links` too while the page's address is known (the host keeps only a link's hash, decision
  `link-tokens-hashed`: a link with a slug frames its short path; otherwise `snippet_note` says to add `?embed=1` to
  the url given when the link was made).
- **Tests**: the host's integration test checks the embed's `frame-ancestors` (any site, a list, kept, cleared) and
  that `/s/<link>` and `/web` still refuse frames; `scripts/web_e2e.sh` frames a public link from a page on another
  origin and checks it draws and the frame's height follows its content.

Not yet: a frame that follows the website's colour scheme; a preview of the embed in the review; per-embed
analytics (none are planned).
