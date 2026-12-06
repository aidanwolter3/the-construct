// A public link embedded in another website (decision `public-link-embeds`) against a running server with
// CONSTRUCT_PUBLIC_WEB=1 (scripts/web_e2e.sh starts one): an agent shares a made-up list of recipes, and a page on
// another origin pastes the snippet share_publicly answers. The frame draws, grows to show the whole list with nothing
// left to scroll inside it, and is taller by a row added to the list. A frame of the plain page, and the embed once the
// owner names only another site, are refused by the browser. Screenshots go to the directory given.
//   node crates/construct-web/tests/embed_e2e.js <base url> <mcp key> <spare port> <out dir>
const http = require('http');
const { chromium } = require('playwright');
const [base, key, port, out] = process.argv.slice(2);
// Another origin than the server's: another port, served here (a page the test fulfils itself would count as a
// public one, which the browser keeps from loopback addresses).
const site = `http://127.0.0.1:${port}`;

function check(ok, what) {
  if (!ok) throw new Error(what);
  console.log('ok   ' + what);
}

async function tool(name, args) {
  const r = await fetch(base + '/v1/mcp', {
    method: 'POST',
    headers: { authorization: 'Bearer ' + key, 'content-type': 'application/json', accept: 'application/json' },
    body: JSON.stringify({ jsonrpc: '2.0', id: 1, method: 'tools/call', params: { name, arguments: args } }),
  });
  const v = await r.json();
  const text = v.result && v.result.content && v.result.content[0].text;
  return text ? JSON.parse(text) : v;
}

async function share(layout, extra) {
  const review = await tool('share_publicly', { layout, new_rows: 'publish', ...extra });
  return tool('share_publicly', { layout, new_rows: 'publish', ...extra, confirm: review.review_id });
}

// The blog's page: a heading, the snippet, a paragraph after it.
const blog = (body) => `<!doctype html><html><head><meta charset="utf-8"><title>Blog</title>
  <style>body{margin:0;font:16px system-ui;background:#fff}main{width:600px;margin:0 auto}</style></head>
  <body><main><h1>My blog</h1>${body}<p id="after">The end.</p></main></body></html>`;

// The frame's height (CSS pixels) once it has stopped changing.
async function settledHeight(page, timeout = 30000) {
  let last = -1;
  let same = 0;
  for (const end = Date.now() + timeout; Date.now() < end;) {
    const h = await page.$eval('iframe', (f) => f.getBoundingClientRect().height);
    same = h === last ? same + 1 : 0;
    if (same >= 4 && h !== 150) return h;
    last = h;
    await page.waitForTimeout(250);
  }
  return last;
}

(async () => {
  await tool('define_collection', { name: 'dishes', fields: [{ name: 'name', type: 'text' }] });
  for (let i = 1; i <= 12; i++) await tool('add_row', { collection: 'dishes', values: { name: `Dish ${i}` } });
  const made = await tool('create_layout', { title: 'Dishes', feeds: [['collections', 'dishes']], layout: {
    type: 'core://Page', id: 'dishes', title: 'Dishes', root: { type: 'core://Scroll', content: {
      type: 'core://Column', padding_h_dp: 16, padding_v_dp: 16, spacing_dp: 8, children: [
        { type: 'core://Text', style: 'Headline', value_expr: 'Dishes' },
        { type: 'core://List', query_key: 'collection:dishes', spacing_dp: 8, item_template: {
          type: 'core://Box', height_dp: 56, padding_h_dp: 12, corner_dp: 10, background: '#e8def8',
          content: { type: 'core://Text', style: 'Title', value_expr: '$item.name' } } }] } } } });
  check(made.id, 'an agent made a list of dishes');
  const shared = await share(made.id, {});
  check(shared.embed && shared.embed.snippet && shared.embed.snippet.includes('?embed=1'),
    'the share answers a snippet: ' + (shared.embed && shared.embed.snippet));
  check(shared.embed.origins === 'any', 'any site may embed it');

  const browser = await chromium.launch();
  const page = await browser.newPage({ viewport: { width: 1000, height: 700 } });
  const errors = [];
  page.on('pageerror', (e) => errors.push(e.message));
  let body = shared.embed.snippet;
  const server = await new Promise((done) => {
    const s = http.createServer((req, res) => {
      res.writeHead(200, { 'content-type': 'text/html; charset=utf-8' });
      res.end(blog(body));
    });
    s.listen(Number(port), '127.0.0.1', () => done(s));
  });

  await page.goto(site + '/post');
  const frame = await (await page.waitForSelector('iframe')).contentFrame();
  await frame.waitForSelector('body.ready', { timeout: 60000 });
  const height = await settledHeight(page);
  await page.screenshot({ path: out + '/embed-blog.png', fullPage: true });
  check(height > 12 * 56, 'the frame grew to its content: ' + height + 'px');
  const width = await page.$eval('iframe', (f) => f.getBoundingClientRect().width);
  check(Math.abs(width - 600) < 1, 'it lays out at the frame\'s width');
  const last = await frame.evaluate(() => window.constructFind('Dish 12'));
  check(last && last[1] < height, 'the last row shows inside the frame, nothing left to scroll: ' + JSON.stringify(last));
  check(await frame.evaluate(() => document.documentElement.classList.contains('embed')), 'the page draws as an embed');
  // A wheel over the frame scrolls the blog, not the frame.
  await page.mouse.move(500, 300);
  await page.mouse.wheel(0, 300);
  await page.waitForTimeout(500);
  check(await page.evaluate(() => scrollY) > 0, 'a wheel over the embed scrolls the blog');

  // A new row reaches the copy, and the next visit's frame is taller by it.
  await tool('add_row', { collection: 'dishes', values: { name: 'Dish 13' } });
  let fresh = false;
  for (let i = 0; i < 40 && !fresh; i++) {
    await page.waitForTimeout(500);
    fresh = (await (await page.request.get(shared.url + '/view')).text()).includes('Dish 13');
  }
  check(fresh, 'a new row reaches the copy');
  await page.goto(site + '/post?again');
  await (await (await page.waitForSelector('iframe')).contentFrame()).waitForSelector('body.ready', { timeout: 60000 });
  const grown = await settledHeight(page);
  check(grown >= height + 56, 'a new row grows the frame: ' + height + 'px to ' + grown + 'px');

  // The plain page refuses frames.
  body = `<iframe src="${shared.url}" data-construct-embed style="width:100%;border:0"></iframe>`;
  await page.goto(site + '/plain');
  await page.waitForTimeout(3000);
  const plain = page.frames().find((f) => f !== page.mainFrame());
  check(!plain || !plain.url().startsWith(base), 'the page without ?embed=1 can\'t be framed: ' + (plain && plain.url()));

  // Once the owner names only another site, this one's frame is refused.
  const only = await share(made.id, { embed_origins: ['https://elsewhere.example'] });
  check(JSON.stringify(only.embed && only.embed.origins) === '["https://elsewhere.example"]', 'only another site now');
  body = shared.embed.snippet;
  await page.goto(site + '/again');
  await page.waitForTimeout(3000);
  const refused = page.frames().find((f) => f !== page.mainFrame());
  check(!refused || !refused.url().startsWith(base), 'a site the owner didn\'t name can\'t frame it');
  check(await page.$eval('iframe', (f) => f.getBoundingClientRect().height) === 150, 'and its frame keeps its size');

  check(errors.length === 0, 'no page errors' + (errors.length ? ': ' + errors.join('; ') : ''));
  await browser.close();
  server.close();
  check((await tool('unshare_publicly', { link: shared.link })).ok, 'unshared');
})().catch((e) => {
  console.error('FAIL ' + e.message);
  process.exit(1);
});
