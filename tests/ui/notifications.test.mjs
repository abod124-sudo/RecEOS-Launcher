// Rec EOS pop-ups while nobody is looking at the launcher: app.js's own
// functions, run with stand-ins for the page and the backend.
// `npm run test:ui`
import { test } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import vm from 'node:vm';

const app = fs.readFileSync(new URL('../../src/app.js', import.meta.url), 'utf8').replaceAll('\r\n', '\n');
const { page: answer } = JSON.parse(fs.readFileSync(new URL('./receos-updates.json', import.meta.url), 'utf8'));

/// A top-level function of app.js, as written there.
function source(name) {
  const found = new RegExp(`^(?:async )?function ${name}\\(.*?^}`, 'ms').exec(app);
  assert.ok(found, `app.js has no function ${name}`);
  return found[0];
}

/// `next`: what receos_updates answers. `focus`: what the page believes.
/// `open`: whether the window really is open. `inbox`: the bell's full list.
function launcher({ next, focus = false, open = false, chatOpen = false, popups = true, game = false,
                    inbox = [], announced = [], bellFails = false } = {}) {
  const cards = [], read = [], bellLoads = [];
  const receos = {
    net: 'receos', label: 'Rec EOS', items: [], loading: false, announced: announced && new Set(announced),
    player: () => ctx.receosPlayer,
    fetch: async () => {
      bellLoads.push(1);
      if (bellFails) throw new Error('offline');
      return inbox;
    },
  };
  const ctx = vm.createContext({
    receosPlayer: { id: 7001 }, receosCursors: { message: 100, chat: 500 }, receosBellAt: 0,
    receosFriendsList: [], chatThreads: [], chatMessagesShown: [], chatOpenId: chatOpen ? 9 : null,
    activeNetwork: 'receos', isGameRunning: game, panelSource: receos, notifSources: { receos }, NOTIF_POP_MAX: 3,
    config: { notifPopups: popups, notifSound: false },
    document: { hasFocus: () => focus, querySelector: () => (chatOpen ? {} : null) },
    window: { radium: {
      receosUpdates: async () => next,
      desktopNotify: async (list) => { cards.push(...list); },
      windowOpen: async () => open,
    } },
    $: () => ({ hidden: true }),
    markChatRead: (id) => read.push(id),
    receosSignedOutBy() {}, renderChatMessages() {}, renderChatList() {}, renderNotifPanel() {}, setNotifBadge() {},
    notifPopStyle: () => null, playNotifChime() {}, addLog() {}, placeholderAvatar: () => '',
    readNotifIds: () => new Set(), desktopCard: (src, it) => ({ id: it.more ? 'more' : `notif:${src.net}:${it.id}` }),
  });
  vm.runInContext(['pollReceosOnce', 'loadNotifications', 'announceNewNotifs', 'notifPrefs', 'launcherInFront', 'deliverNotifPops']
    .map(source).join('\n'), ctx);
  return { ctx, cards, read, bellLoads };
}
const ids = (cards) => cards.map(c => c.id);
const notice = { ...answer, chat: [] };
const chat = { ...answer, notifications: [] };
const NOTICE = `notif:receos:${answer.notifications[0].id}`;

test('a notice that comes while the launcher is minimized pops up, once', async () => {
  const l = launcher({ next: notice, inbox: answer.notifications });
  await l.ctx.pollReceosOnce();
  assert.deepEqual(ids(l.cards), [NOTICE]);
  // The bell read again (the window coming back) shows nothing twice.
  await l.ctx.loadNotifications(l.ctx.notifSources.receos);
  assert.equal(l.cards.length, 1);
});

test('a notice pops up even when the bell cannot be read just then', async () => {
  const l = launcher({ next: notice, bellFails: true });
  await l.ctx.pollReceosOnce();
  assert.deepEqual(ids(l.cards), [NOTICE]);
});

test('nothing new: no pop-up, and the bell is left alone', async () => {
  const l = launcher({ next: { ...answer, chat: [], notifications: [] } });
  await l.ctx.pollReceosOnce();
  assert.equal(l.cards.length + l.bellLoads.length, 0);
});

test('what was there at sign-in is not announced', async () => {
  const l = launcher({ next: notice, inbox: answer.notifications, announced: null });
  await l.ctx.pollReceosOnce();
  assert.equal(l.cards.length, 0);
});

test('pop-ups off, or the game running: none, and none later either', async () => {
  for (const held of [{ popups: false }, { game: true }]) {
    const l = launcher({ next: answer, inbox: answer.notifications, ...held });
    await l.ctx.pollReceosOnce();
    l.ctx.config.notifPopups = true;
    l.ctx.isGameRunning = false;
    await l.ctx.loadNotifications(l.ctx.notifSources.receos);
    assert.equal(l.cards.length, 0);
  }
});

test('a pile that came while away is three cards', async () => {
  const pile = Array.from({ length: 40 }, (_, i) => ({ ...answer.notifications[0], id: `m${i}`, sentTime: String(100 + i) }));
  const l = launcher({ next: { ...notice, notifications: pile }, inbox: pile });
  await l.ctx.pollReceosOnce();
  assert.deepEqual(ids(l.cards), ['more', 'notif:receos:m38', 'notif:receos:m39']);
});

test('the open chat pops up and stays unread while the window is minimized', async () => {
  // Minimized, the page can still say it has the focus.
  const l = launcher({ next: chat, chatOpen: true, focus: true, open: false });
  await l.ctx.pollReceosOnce();
  assert.deepEqual(ids(l.cards), ['receos-chat:9']);
  assert.deepEqual(l.read, []);
});

test('the open chat in front of the player is read, with no pop-up', async () => {
  const l = launcher({ next: chat, chatOpen: true, focus: true, open: true });
  await l.ctx.pollReceosOnce();
  assert.deepEqual(l.cards, []);
  assert.deepEqual(l.read, [9]);
});
