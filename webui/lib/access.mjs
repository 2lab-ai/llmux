// Web grants are independent of daemon credentials and client keys. Only a
// verified SSO principal, never an email submitted with a request, gets a role.
import crypto from 'node:crypto';
import fs from 'node:fs';
import path from 'node:path';

const roles = new Set(['member', 'account_manager']);
const record = o => o && typeof o === 'object' && !Array.isArray(o);
const only = (o, fields) => record(o) && Object.keys(o).every(k => fields.includes(k));
const revision = n => Number.isSafeInteger(n) && n >= 0;
const subject = id => typeof id === 'string' && /^[A-Za-z0-9_.:-]{1,128}$/.test(id);

export function fail(status) {
  throw Object.assign(new Error('WebUI request rejected'), { status });
}

function mailbox(value) {
  if (typeof value !== 'string') return null;
  const email = value.trim().toLowerCase();
  if (email.length > 254 || !/^[a-z0-9_+%.-]{1,64}@[a-z0-9.-]+$/.test(email)) return null;
  const [local, domain] = email.split('@');
  if (local.startsWith('.') || local.endsWith('.') || local.includes('..') || !domain.includes('.')) return null;
  return domain.split('.').every(s => /^[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?$/.test(s)) ? email : null;
}

function validate(doc) {
  if (!only(doc, ['version', 'revision', 'admins', 'grants']) || doc.version !== 1 ||
      !revision(doc.revision) || !Array.isArray(doc.grants) ||
      ('admins' in doc && (!Array.isArray(doc.admins) || !doc.admins.length))) fail(503);
  const emails = new Set(), ids = new Set();
  for (const row of doc.admins || []) {
    if (!only(row, ['email', 'subject']) || !subject(row.subject)) fail(503);
  }
  for (const row of doc.grants) {
    if (!only(row, ['email', 'subject', 'role']) || !roles.has(row.role)) fail(503);
  }
  for (const row of [...(doc.admins || []), ...doc.grants]) {
    row.email = mailbox(row.email);
    if (!row.email || emails.has(row.email)) fail(503);
    emails.add(row.email);
    if ('subject' in row) {
      if (!subject(row.subject) || ids.has(row.subject)) fail(503);
      ids.add(row.subject);
    }
  }
  return doc;
}

// The issuer maps OAuth users and Slack logins to the same case-sensitive
// subject. Only Google's verified-email flow can satisfy an unbound invitation.
export function authorize(doc, me) {
  const u = me?.user;
  if (!subject(u?.slackUserId) || !['slack', 'google', 'microsoft'].includes(u.provider) ||
      typeof me.isAdmin !== 'boolean') fail(403);
  // /auth/me historically omits verification flags. The issuer already
  // enforces verification during Google login. Never override a negative
  // assertion if an issuer starts returning the flag explicitly.
  if (u.provider === 'google' && ['verified_email', 'email_verified', 'emailVerified']
      .some(k => Object.hasOwn(u, k) && u[k] !== true)) fail(403);
  const id = u.slackUserId;
  const email = mailbox(u.email);
  const matches = row => row.subject ? row.subject === id : u.provider === 'google' && row.email === email;
  const admin = me.isAdmin === true && (!doc.admins || doc.admins.some(row => row.subject === id));
  const bound = doc.grants.find(g => g.subject === id);
  const role = admin ? 'admin' : (bound || doc.grants.find(matches))?.role;
  if (!role) fail(403);
  const name = typeof u.name === 'string' ? u.name.replace(/[<>\x00-\x1f]/g, '').slice(0, 100) : '';
  return { id, role, user: { name: name || email || role, email } };
}

export function publicRoster({ revision, grants }) {
  return { revision, grants: grants.map(({ email, role }) => ({ email, role })) };
}

// Publish the lock and its unique owner marker atomically. POSIX rename
// cannot replace a nonempty directory. Only prune the exact marker of a
// dead writer, never an active or unrecognized owner. A successor's marker
// has a different name even when two processes race to recover.
function acquire(lock) {
  const owner = process.pid + '-' + crypto.randomUUID();
  const staging = lock + '.' + owner;
  fs.mkdirSync(staging, {mode:0o700});
  try {
    fs.writeFileSync(path.join(staging,owner),'',{flag:'wx',mode:0o600});
    for (let i=0;i<3;i++) {
      try {
        fs.renameSync(staging,lock);
        return () => {
          fs.unlinkSync(path.join(lock,owner));
          try { fs.rmdirSync(lock); }
          catch (err) { if (!['ENOENT','ENOTEMPTY','EEXIST'].includes(err.code)) throw err; }
        };
      } catch (err) {
        if (!['ENOTEMPTY','EEXIST'].includes(err.code)) throw err;
      }
      try {
        if (!fs.lstatSync(lock).isDirectory()) fail(503);
        const entries = fs.readdirSync(lock);
        if (!entries.length) continue;
        const match = entries.length === 1 && /^([1-9]\d{0,9})-[a-f\d-]{36}$/.exec(entries[0]);
        if (!match) fail(409);
        try { process.kill(Number(match[1]),0); fail(409); }
        catch (err) { if (err.code !== 'ESRCH') fail(409); }
        fs.unlinkSync(path.join(lock,entries[0]));
      } catch (err) { if (err.code !== 'ENOENT') throw err; }
    }
    fail(409);
  } finally {
    fs.rmSync(path.join(staging,owner),{force:true});
    try { fs.rmdirSync(staging); } catch (err) { if (err.code !== 'ENOENT') throw err; }
  }
}

export function createRoster({ file, required, requireAdmins = false, configPath, publicDirs }) {
  const real = p => fs.realpathSync(p);
  const location = path.resolve(file);
  let pinned = requireAdmins;
  function read() {
    let fd;
    try {
      let dir;
      try { dir = real(path.dirname(location)); }
      catch (err) {
        if (err.code === 'ENOENT' && !required && !pinned) return {version:1,revision:0,grants:[]};
        throw err;
      }
      const target = path.join(dir, path.basename(location));
      if (target === path.resolve(configPath) || publicDirs.some(root => {
        if (!fs.existsSync(root)) return false;
        const base = real(root);
        return target === base || target.startsWith(base + path.sep);
      })) fail(503);
      try {
        fd = fs.openSync(location, fs.constants.O_RDONLY | fs.constants.O_NOFOLLOW | fs.constants.O_NONBLOCK);
      } catch (err) {
        if (err.code === 'ENOENT' && !required && !pinned) return { version: 1, revision: 0, grants: [] };
        throw err;
      }
      const stat = fs.fstatSync(fd);
      if (!stat.isFile() || stat.size > 1024 * 1024 || stat.nlink !== 1) fail(503);
      const doc = validate(JSON.parse(fs.readFileSync(fd, 'utf8')));
      if (pinned && !doc.admins) fail(503);
      if (doc.admins) pinned = true;
      return doc;
    } catch { fail(503); }
    finally { if (fd !== undefined) fs.closeSync(fd); }
  }

  function change(actor, body) {
    const email = mailbox(body?.email);
    if (!only(body, ['email', 'role', 'revision']) || !email || !revision(body.revision) ||
        !(body.role === null || roles.has(body.role))) fail(400);
    if (actor.role !== 'admin') fail(403);
    // Synchronous read/compare/replace is one turn of the event loop. An
    // adjacent exclusive lock also serializes separate server processes.
    const lock = location + '.lock';
    const tmp = location + '.' + crypto.randomUUID() + '.tmp';
    let release, created = false;
    try {
      if (!required && !pinned) fs.mkdirSync(path.dirname(location),{recursive:true,mode:0o700});
      release = acquire(lock);
      const doc = read();
      if (actor.me && authorize(doc, actor.me).role !== 'admin') fail(403);
      if (actor.user.email === email || doc.admins?.some(a => a.email === email)) fail(400);
      if (doc.revision !== body.revision) fail(409);
      const row = doc.grants.find(g => g.email === email);
      if (body.role === null) {
        if (!row) fail(409);
        doc.grants.splice(doc.grants.indexOf(row), 1);
      } else if (row) row.role = body.role; // preserve an existing subject
      else doc.grants.push({ email, role: body.role });
      doc.revision++;
      const text = JSON.stringify(validate(doc), null, 2) + '\n';
      if (Buffer.byteLength(text) > 1024 * 1024) fail(413);
      const fd = fs.openSync(tmp, 'wx', 0o600);
      created = true;
      try { fs.writeFileSync(fd, text); fs.fsyncSync(fd); } finally { fs.closeSync(fd); }
      fs.renameSync(tmp, location);
      created = false;
      return publicRoster(doc);
    } catch (err) {
      if (err.status) throw err;
      fail(err.code === 'EEXIST' ? 409 : 503);
    } finally {
      if (created) fs.rmSync(tmp, { force: true });
      release?.();
    }
  }
  return { read, change };
}
