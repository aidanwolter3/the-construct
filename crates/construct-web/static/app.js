// The web client's page (decision `web-client`): starts the WebAssembly client, and when there is no session
// asks for the pod code, which the server turns into a session cookie (the code is not kept here).
import init, { start, start_public } from "/web/construct_web.js";

// scripts/web_build.sh names the client's files by a hash of their content, rewrites the names above and in the
// page, and puts the fonts' hash here: the client asks for them with it (decision `web-client-cache`).
globalThis.constructFontVersion = "FONT_VERSION";

const $ = (id) => document.getElementById(id);
const web = { "x-construct-client": "web" };

async function hasSession() {
  // A caller without a pod gets 401 here (the construct itself answers its "Open your pod" page).
  const r = await fetch("/v1/auth/sign-ins", { headers: web });
  return r.ok;
}

// A public link (/s/<link>, or a chosen /<handle>/<slug>, with /<row> for one row's screen; decisions
// `public-web-links`, `public-links-share-the-closure`, `public-row-links`): its copy, read-only, for anyone; no
// pod, no sign-in.
const shared = location.pathname.match(
  /^(\/s\/pub-[a-z0-9]+|\/@?[a-z][a-z0-9-]+\/[a-z0-9-]+)(?:\/([a-z0-9_-]+))?\/?$/,
);

// `?embed=1` on a public link: drawn in another site's frame (decision `public-link-embeds`), with no page
// background or loading text; the client sizes the frame to its content.
if (shared && new URLSearchParams(location.search).get("embed") === "1") {
  document.documentElement.classList.add("embed");
}

async function run() {
  if (shared) {
    await init();
    await start_public(shared[1], shared[2]);
    $("loading").hidden = true;
    return;
  }
  if (!(await hasSession())) {
    $("loading").hidden = true;
    $("sign-in").hidden = false;
    $("code").focus();
    return;
  }
  await init();
  await start();
  $("loading").hidden = true;
}

$("code-form").addEventListener("submit", async (e) => {
  e.preventDefault();
  $("code-error").textContent = "";
  const r = await fetch("/web/session", {
    method: "POST",
    headers: { ...web, "content-type": "application/json" },
    body: JSON.stringify({ code: $("code").value.trim() }),
  });
  if (r.ok) {
    location.reload();
  } else if (r.status === 429) {
    $("code-error").textContent = "Too many tries. Wait a minute and try again.";
  } else {
    $("code-error").textContent = "That code didn't open a pod.";
  }
});

run().catch((e) => {
  $("loading").classList.add("failed");
  $("loading").textContent = "Couldn't open your pod: " + e;
});
