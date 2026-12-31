// The saved Rec EOS sign-in at start-up, with no way to the server yet:
// app.js's own functions, with stand-ins for the page, the backend and time.
// `npm run test:ui`
import { test } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import vm from 'node:vm';

const app = fs.readFileSync(new URL('../../src/app.js', import.meta.url), 'utf8').replaceAll('\r\n', '\n');
function source(name) {
  const found = new RegExp(`^(?:async )?function ${name}\\(.*?^}`, 'ms').exec(app);
  assert.ok(found, `app.js has no function ${name}`);
  return found[0];
}

const UNREACHABLE = { authenticated: false, hasSession: true, error: "Couldn't reach Rec EOS" };
const PLAYER = { id: 7001, userName: 'tester' };
const IN = { authenticated: true, player: PLAYER };

/// `answers`: what receos_auth_status says, in turn (the last one from then on).
function launcher(answers, { loginOpen = false } = {}) {
  const l = { asked: 0, applied: [], logs: [], closed: 0, timer: null, now: 1_000_000 };
  const ctx = vm.createContext({
    receosPlayer: null, receosAuthTimer: null, receosAuthAsking: false, receosAuthTries: 0, receosAuthAt: 0,
    Math: Object.assign(Object.create(Math), { min: Math.min, random: () => 0 }),
    Date: { now: () => l.now },
    setTimeout: (run, ms) => (l.timer = { run, ms }),
    clearTimeout: (t) => { if (t && t === l.timer) l.timer = null; },
    window: { radium: { receosAuthStatus: async () => {
      const a = answers[Math.min(l.asked++, answers.length - 1)];
      if (typeof a === 'function') return a(ctx);
      return a;
    } } },
    $: () => ({ style: { display: loginOpen ? 'flex' : 'none' } }),
    closeReceosLogin: () => { l.closed++; },
    addLog: (text) => l.logs.push(text),
    applyReceosAuth: (player, how) => { ctx.receosPlayer = player; l.applied.push([player?.id ?? null, !!how?.expired]); },
  });
  vm.runInContext(['receosAuthWait', 'refreshReceosAuth', 'hurryReceosAuth'].map(source).join('\n'), ctx);
  l.ctx = ctx;
  l.tick = async () => { const t = l.timer; l.now += t.ms; await t.run(); return t.ms / 1000; };
  return l;
}

test('no network at start: it asks again until it is signed in, then stops', async () => {
  const l = launcher([UNREACHABLE, UNREACHABLE, () => { throw new Error('ipc'); }, IN]);
  await l.ctx.refreshReceosAuth();
  assert.deepEqual(l.applied, []);
  const waits = [await l.tick(), await l.tick(), await l.tick()];
  assert.deepEqual(waits, [5, 10, 20]);
  assert.deepEqual(l.applied, [[7001, false]]);
  assert.equal(l.timer, null);
  assert.equal(l.logs.length, 1); // said once, not at every try
});

test('the wait grows to 5 minutes and is spread out', () => {
  const { ctx } = launcher([IN]);
  assert.equal(ctx.receosAuthWait(50, 0), 300);
  assert.equal(ctx.receosAuthWait(50, 1), 450);
  assert.equal(ctx.receosAuthWait(0, 1), 7.5);
});

test('signed out, or an expired sign-in: no more tries', async () => {
  for (const [answer, expired] of [[{ authenticated: false }, false], [{ authenticated: false, reason: 'expired' }, true]]) {
    const l = launcher([UNREACHABLE, answer]);
    await l.ctx.refreshReceosAuth();
    await l.tick();
    assert.deepEqual(l.applied, [[null, expired]]);
    assert.equal(l.timer, null);
  }
});

test('the network back or the window in front: asked right away, but only while a try is due', async () => {
  const l = launcher([UNREACHABLE, IN]);
  await l.ctx.refreshReceosAuth();
  l.ctx.hurryReceosAuth(); // it only just asked
  assert.equal(l.asked, 1);
  l.now += 6000;
  await l.ctx.hurryReceosAuth();
  await new Promise(setImmediate);
  assert.deepEqual(l.applied, [[7001, false]]);
  l.now += 60000;
  l.ctx.hurryReceosAuth();
  assert.equal(l.asked, 2);
});

test('signed in by hand while it asked: that sign-in stays', async () => {
  const l = launcher([(ctx) => { ctx.receosPlayer = { id: 42 }; return IN; }]);
  await l.ctx.refreshReceosAuth();
  assert.deepEqual(l.applied, []);
  assert.equal(l.ctx.receosPlayer.id, 42);
});

test('an open sign-in window closes once it gets through', async () => {
  const l = launcher([UNREACHABLE, IN], { loginOpen: true });
  await l.ctx.refreshReceosAuth();
  assert.equal(l.closed, 0);
  await l.tick();
  assert.equal(l.closed, 1);
});
