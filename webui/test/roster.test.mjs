import { test } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import crypto from 'node:crypto';
import { spawnSync } from 'node:child_process';
import { createRoster } from '../lib/access.mjs';

const actor = {role:'admin',user:{email:'owner@example.test'}};
const grant = {email:'user@example.test',role:'account_manager',revision:0};

function fixture(t) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(),'llmux-roster-'));
  t.after(()=>fs.rmSync(dir,{force:true,recursive:true}));
  const file = path.join(dir,'private','access.json');
  return {file, options:{file,configPath:path.join(dir,'config.json'),publicDirs:[]}};
}

test('an absent optional directory is empty, a required or pinned directory stays closed',t=>{
  const {file,options}=fixture(t);
  for (const flag of ['required','requireAdmins']) {
    assert.throws(()=>createRoster({...options,[flag]:true}).read(),{status:503});
  }
  const roster=createRoster(options);
  assert.deepEqual(roster.read().grants,[]);
  assert.equal(fs.existsSync(path.dirname(file)),false);
  assert.equal(roster.change(actor,grant).revision,1);
  assert.equal(roster.read().grants[0].role,grant.role);
});

test('recover a terminated roster writer, never a live one, and preserve optimistic concurrency',t=>{
  const {file,options}=fixture(t);
  const roster=createRoster(options);
  const lock=file+'.lock';
  fs.mkdirSync(lock,{recursive:true});
  const live=path.join(lock,process.pid+'-'+crypto.randomUUID());
  fs.writeFileSync(live,'');
  assert.throws(()=>roster.change(actor,grant),{status:409});
  assert.ok(fs.existsSync(live));
  const child=spawnSync(process.execPath,['-e','process.exit(0)']);
  assert.equal(child.status,0);
  fs.renameSync(live,path.join(lock,child.pid+'-'+crypto.randomUUID()));
  assert.equal(roster.change(actor,grant).revision,1);
  assert.throws(()=>roster.change(actor,grant),{status:409});
  assert.deepEqual(fs.readdirSync(path.dirname(file)),['access.json']);
});
