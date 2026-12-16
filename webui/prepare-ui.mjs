// Build the console's UI kit in isolation. Never run npm in an operator's
// checkout or publish a partial build over an existing installation.
import { execFileSync } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const webui = path.dirname(fileURLToPath(import.meta.url));
const repository = 'https://github.com/2lab-ai/ui.git';
const commit = '867b1e5dcc285ac8a6e65988a1961aa075cffdec';
const version = '0.53.0';
const target = path.resolve(process.env.UI_DIST || path.join(webui, 'ui-dist'));

function checkTarget() {
  if (fs.lstatSync(target, { throwIfNoEntry: false })) {
    throw new Error('UI_DIST already exists. Choose a new directory to install a different build.');
  }
}

function checkCommit(dir) {
  const head = execFileSync('git', ['rev-parse', '--verify', 'HEAD'], { cwd: dir, encoding: 'utf8' }).trim();
  if (head !== commit) throw new Error('expected UI commit ' + commit);
}

function checkBuild(dist) {
  const required = new Set(['index.js', 'resource-picker.js']);
  const assets = path.join(webui, 'public');
  for (const file of fs.readdirSync(assets).filter(f => /\.(html|js|css)$/.test(f))) {
    const text = fs.readFileSync(path.join(assets, file), 'utf8');
    for (const [, name] of text.matchAll(/["']\/ui\/([\w.-]+\.(?:css|js))["']/g)) {
      if (name !== 'llmux-model-mark.js') required.add(name); // virtual module served by server.mjs
    }
  }
  for (const name of required) {
    const file = fs.lstatSync(path.join(dist, name), { throwIfNoEntry: false });
    if (!file?.isFile() || !file.size) throw new Error('missing UI asset ' + name);
  }
}

function prepare(source) {
  if (process.argv.length > 3) throw new Error('usage: node webui/prepare-ui.mjs [--check | local-ui-checkout]');
  if (source === '--check') {
    checkBuild(target);
    console.log('Required UI assets present in ' + target);
    return;
  }
  checkTarget();
  // A Git hook can pass GIT_DIR, GIT_WORK_TREE or an index from another checkout.
  const local = execFileSync('git', ['rev-parse', '--local-env-vars'], { encoding: 'utf8' });
  for (const name of local.trim().split('\n')) delete process.env[name];
  if (source) checkCommit(source);

  // A fresh checkout excludes uncommitted edits, ignored dist and node_modules.
  // Keep staging on the destination filesystem for a single rename on success.
  const stage = fs.mkdtempSync(path.join(path.dirname(target), '.llmux-ui-build-'));
  const run = (cmd, ...args) => execFileSync(cmd, args, { cwd: stage, stdio: 'inherit' });
  try {
    run('git', 'init', '--quiet');
    run('git', 'fetch', '--no-tags', '--depth=1', source ? path.resolve(source) : repository, commit);
    run('git', 'checkout', '--quiet', '--detach', commit);
    checkCommit(stage);
    const pkg = JSON.parse(fs.readFileSync(path.join(stage, 'package.json'), 'utf8'));
    if (pkg.name !== '@2lab.ai/ui' || pkg.version !== version) throw new Error('unexpected UI package');
    run('npm', 'ci', '--include=dev', '--ignore-scripts', '--no-audit', '--no-fund');
    run('npm', 'run', 'build');
    const dist = path.join(stage, 'dist');
    checkBuild(dist);
    checkTarget();
    fs.renameSync(dist, target);
    console.log('Installed @2lab.ai/ui ' + version + ' (' + commit + ') in ' + target);
  } finally {
    fs.rmSync(stage, { recursive: true, force: true });
  }
}

try { prepare(process.argv[2]); }
catch (error) { console.error('UI installation failed: ' + error.message); process.exitCode = 1; }
