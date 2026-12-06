// Embeds of public links (decision `public-link-embeds`), loaded by another site's page from the server's `/embed.js`:
// sizes each <iframe data-construct-embed> to the height its page posts ({construct: "size", height}), so the
// framed page shows whole, with no scrollbar of its own. Only messages from this server's pages, and only from the
// frame they size, are read.
(() => {
  const script = document.currentScript;
  const server = script && script.src ? new URL(script.src).origin : null;
  if (!server || (window.constructEmbeds && window.constructEmbeds.has(server))) return;
  (window.constructEmbeds ||= new Set()).add(server);
  addEventListener("message", (e) => {
    const d = e.data;
    if (e.origin !== server || !d || d.construct !== "size") return;
    const height = Number(d.height);
    if (!Number.isFinite(height) || height <= 0) return;
    for (const frame of document.querySelectorAll("iframe[data-construct-embed]")) {
      if (frame.contentWindow === e.source) {
        frame.style.height = Math.ceil(Math.min(height, 100000)) + "px";
      }
    }
  });
})();
