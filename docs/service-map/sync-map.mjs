// Run "node sync-map.mjs" after editing the manifest, inline JS or CSS. Add --check for a read-only test.
import { readFileSync, writeFileSync } from 'node:fs';
import { createHash } from 'node:crypto';
import assert from 'node:assert/strict';
const here = name => new URL(name, import.meta.url);
const read = name => readFileSync(here(name), 'utf8').replace(/^\uFEFF/, '').replace(/\r\n?/g, '\n');
const data = JSON.parse(read('services.json'));
const projects = 'host web client daemon verifier adapter bench725 config lean4 dashboard'.split(' ');
assert.equal(data.schema_version, 1);
assert.deepEqual(data.repositories.map(r => r.id).sort(), projects.sort());
assert.ok(data.repositories.every(r => r.visibility === 'public'));
assert.deepEqual(data.external.map(n => n.id).sort(), ['cli','github','goldbach','lean','pg','worker']);
const nodes = new Map([...data.repositories, ...data.external].map(n => [n.id, n]));
for (const e of [...data.edges, ...data.pins]) assert.ok(nodes.has(e.from) && nodes.has(e.to));
for (const p of data.pins) assert.equal(p.match, p.sha === nodes.get(p.to).sha);
const payload = JSON.stringify(data).replace(/[<>&]/g, c => '\\u00' + c.charCodeAt(0).toString(16));
const html = read('index.html');
const block = /(<script id="services" type="application\/json">)[\s\S]*?(<\/script>)/g;
assert.equal([...html.matchAll(block)].length, 1);
let next = html.replace(block, (_, start, end) => start + payload + end);
for (const tag of ['script', 'style']) {
  const body = next.split('<' + tag + '>')[1].split('</' + tag + '>')[0];
  const hash = createHash('sha256').update(body).digest('base64');
  const policy = new RegExp(tag + "-src 'sha256-[A-Za-z0-9+/=]+'");
  assert.match(next, policy);
  next = next.replace(policy, tag + "-src 'sha256-" + hash + "'");
}
if (process.argv.includes('--check')) assert.ok(next === html, 'Run node sync-map.mjs to update index.html');
else if (next !== html) writeFileSync(here('index.html'), next);
