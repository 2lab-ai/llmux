import test from 'node:test';
import assert from 'node:assert/strict';
import { spawn, spawnSync } from 'node:child_process';
import { once } from 'node:events';
import fs from 'node:fs';
import http from 'node:http';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const webui = fileURLToPath(new URL('../', import.meta.url));
function temporary(t) {
  const home = fs.mkdtempSync(path.join(os.tmpdir(), 'llmux-package-'));
  t.after(() => fs.rmSync(home, { recursive: true, force: true }));
  return home;
}

function prepare(target, source = webui, env = {}) {
  // The llmux checkout itself is a real Git source at the wrong revision.
  return spawnSync(process.execPath, [path.join(webui, 'prepare-ui.mjs'), source], {
    env: { ...process.env, ...env, UI_DIST: target }, encoding: 'utf8'
  });
}

test('reject a different local commit before building or creating the destination', t => {
  const home = temporary(t);
  const result = prepare(path.join(home, 'ui'));
  assert.notEqual(result.status, 0);
  assert.match(result.stderr, /expected UI commit/);
  assert.deepEqual(fs.readdirSync(home), []);
});

test('inherited Git state cannot redirect source checks or a checkout into an unrelated repository', t => {
  const home = temporary(t);
  const result = prepare(path.join(home, 'ui'), webui, { GIT_DIR: path.join(home, 'other.git') });
  assert.notEqual(result.status, 0);
  assert.match(result.stderr, /expected UI commit/);
  assert.deepEqual(fs.readdirSync(home), []);
});

test('offline verification rejects a partial kit and leaves it untouched', t => {
  const home = temporary(t);
  fs.writeFileSync(path.join(home, 'index.js'), 'export default 1');
  const result = prepare(home, '--check');
  assert.notEqual(result.status, 0);
  assert.match(result.stderr, /missing UI asset resource-picker\.js/);
  assert.deepEqual(fs.readdirSync(home), ['index.js']);
});

test('refuse existing directories and links before attempting a build', t => {
  const home = temporary(t);
  const dir = path.join(home, 'kit'), link = path.join(home, 'link');
  fs.mkdirSync(dir);
  fs.writeFileSync(path.join(dir, 'data'), 'keep');
  fs.symlinkSync(dir, link);
  for (const target of [dir, link]) {
    const result = prepare(target);
    assert.notEqual(result.status, 0);
    assert.match(result.stderr, /already exists/);
    assert.equal(fs.readFileSync(path.join(dir, 'data'), 'utf8'), 'keep');
    assert.equal(fs.readlinkSync(link), dir);
  }
});

test('a missing or empty picker blocks pages without breaking the API or redirecting to a CDN', async t => {
  const home = temporary(t);
  fs.copyFileSync(path.join(webui, 'server.mjs'), path.join(home, 'server.mjs'));
  for (const dir of ['lib', 'public']) fs.symlinkSync(path.join(webui, dir), path.join(home, dir));

  const probe = http.createServer().listen(0, '127.0.0.1');
  await once(probe, 'listening');
  const port = probe.address().port;
  probe.close();
  await once(probe, 'close');
  const child = spawn(process.execPath, [path.join(home, 'server.mjs')], {
    env: { HOME: home, PORT: String(port), BIND: '127.0.0.1', LLMUX_CONFIG: path.join(home, 'daemon.json'),
      TRANSCRIPT_ROOTS: home, LLMUX_URL: 'http://127.0.0.1:1' }
  });
  t.after(async () => {
    if (child.exitCode === null && child.signalCode === null) { child.kill(); await once(child, 'exit'); }
  });
  await once(child.stdout, 'data', { signal: AbortSignal.timeout(5000) });
  const get = route => fetch('http://127.0.0.1:' + port + route, { redirect: 'manual' });
  assert.equal((await get('/api/whoami')).status, 200);
  const missing = await get('/');
  assert.equal(missing.status, 503);
  assert.match(await missing.text(), /prepare-ui\.mjs/);
  assert.equal((await get('/ui/resource-picker.js')).status, 404);
  assert.equal((await get('/ui/llmux-model-mark.js')).status, 404);

  const dist = path.join(home, 'ui-dist');
  fs.mkdirSync(dist);
  const picker = path.join(dist, 'resource-picker.js');
  fs.writeFileSync(picker, '');
  assert.equal((await get('/settings')).status, 503);
  fs.writeFileSync(picker, 'export default 1');
  assert.equal((await get('/')).status, 200);
  const asset = await get('/ui/resource-picker.js');
  assert.equal(await asset.text(), 'export default 1');
  assert.match(asset.headers.get('cache-control'), /no-cache|no-store/);
  assert.equal((await get('/ui/unknown.js')).status, 404);
});
