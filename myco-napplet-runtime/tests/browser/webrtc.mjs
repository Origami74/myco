// NAP-WEBRTC binding in the Myco supplement: the wire of each call, results,
// errors, and event delivery.
// node webrtc.mjs — no browser needed: the binding only posts and listens.
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import vm from 'node:vm';

const supplement = readFileSync(new URL('../../assets/myco-prelude.js', import.meta.url), 'utf8');

function harness(domains = ['shell', 'webrtc'], timers = null) {
  const posted = [];
  const listeners = [];
  const parent = { postMessage: (m) => posted.push(structuredClone(m)) };
  const window = {
    parent,
    addEventListener: (type, fn) => { if (type === 'message') listeners.push(fn); },
  };
  const errors = [];
  // With fake timers the clock is fake too: firing a timer means its time
  // came, so the clock moves to when it was due. Request deadlines check the
  // clock, not merely that a timer fired.
  let clock = 0;
  const context = vm.createContext({
    window, crypto, TextDecoder, Uint8Array, Promise, Set, Map, Object, Error,
    JSON, clearTimeout, decodeURIComponent, Array, navigator: {},
    performance: timers ? { now: () => clock } : performance,
    console: { error: (...a) => errors.push(a) },
    setTimeout: timers
      ? (fn, ms) => {
          const due = clock + ms;
          timers.push({ fn: () => { clock = Math.max(clock, due); fn(); }, ms });
          return timers.length;
        }
      : (fn, ms) => { const t = setTimeout(fn, ms); t.unref(); return t; },
    Navigator: function () {},
  });
  context.Navigator.prototype = {};
  vm.runInContext(supplement + `\nMycoPrelude.install({ domains: ${JSON.stringify(domains)} });`, context);
  const deliver = (data) => listeners.forEach((fn) => fn({ source: parent, data }));
  const last = (type) => posted.filter((m) => m.type === type).at(-1);
  return { napplet: window.napplet, posted, deliver, last, errors };
}

const PK = 'bb'.repeat(32);
// Objects made in the vm context have its prototypes: compare as data.
const plain = (v) => JSON.parse(JSON.stringify(v));

// Not offered: nothing installed.
{
  const h = harness(['shell']);
  assert.equal(h.napplet.webrtc, undefined);
}

// open: the request goes out as given; the session comes back.
{
  const h = harness();
  const request = {
    scope: { type: 'room', room: 'game-1', peers: [PK] },
    channel: 'doodleduo', ordered: false, maxRetransmits: 0,
    identity: 'account', admission: 'napplet',
    signaling: { neighborhood: 'neighborhood://h1' },
  };
  const opened = h.napplet.webrtc.open(request);
  const call = h.last('webrtc.open');
  assert.deepEqual(call.request, request);
  assert.equal(typeof call.id, 'string');
  const session = { id: 'webrtc-1', scope: request.scope, channel: 'doodleduo', state: 'connecting' };
  h.deliver({ type: 'webrtc.open.result', id: call.id, session });
  assert.deepEqual(plain(await opened), { session });
}

// open: an error rejects with the spec's string.
{
  const h = harness();
  const opened = h.napplet.webrtc.open({ scope: { type: 'room', room: 'r' } });
  h.deliver({ type: 'webrtc.open.result', id: h.last('webrtc.open').id, error: 'signaling unavailable' });
  await assert.rejects(opened, /signaling unavailable/);
}

// send, sendBytes, close, admit: their envelopes, and errors.
{
  const h = harness();
  const w = h.napplet.webrtc;

  const sent = w.send('webrtc-1', { jump: true });
  const s = h.last('webrtc.send');
  assert.equal(s.sessionId, 'webrtc-1');
  assert.deepEqual(s.payload, { jump: true });
  h.deliver({ type: 'webrtc.send.result', id: s.id });
  assert.equal(await sent, undefined);

  const bytes = w.sendBytes('webrtc-1', 'AAEC/w==');
  const b = h.last('webrtc.sendBytes');
  assert.equal(b.bytes, 'AAEC/w==');
  h.deliver({ type: 'webrtc.sendBytes.result', id: b.id, error: 'peer unavailable' });
  await assert.rejects(bytes, /peer unavailable/);

  const closed = w.close('webrtc-1');
  const c = h.last('webrtc.close');
  assert.equal('reason' in c, false, 'no reason given, none sent');
  h.deliver({ type: 'webrtc.close.result', id: c.id });
  await closed;
  w.close('webrtc-1', 'bye');
  assert.equal(h.last('webrtc.close').reason, 'bye');

  const admitted = w.admit('webrtc-1', PK, 'yes');
  const a = h.last('webrtc.admit');
  assert.deepEqual([a.sessionId, a.pubkey, a.accept], ['webrtc-1', PK, false], 'only `true` admits');
  h.deliver({ type: 'webrtc.admit.result', id: a.id });
  await admitted;
  w.admit('webrtc-1', PK, true);
  assert.equal(h.last('webrtc.admit').accept, true);

  // A result for another call is not this one's.
  const pending = w.send('webrtc-1', 1);
  h.deliver({ type: 'webrtc.send.result', id: 'someone-else', error: 'x' });
  h.deliver({ type: 'webrtc.send.result', id: h.last('webrtc.send').id });
  await pending;
}

// Events reach every handler until it closes; a throwing handler is contained.
{
  const h = harness();
  const seen = [];
  const one = h.napplet.webrtc.onEvent((e) => seen.push(['one', e.type]));
  h.napplet.webrtc.onEvent(() => { throw new Error('boom'); });
  h.napplet.webrtc.onEvent((e) => seen.push(['two', e.type]));
  const event = { type: 'request', sessionId: 'webrtc-1', pubkey: PK, identity: 'account' };
  h.deliver({ type: 'webrtc.event', event });
  one.close();
  h.deliver({ type: 'webrtc.event', event: { type: 'peer', sessionId: 'webrtc-1', pubkey: PK, state: 'joined' } });
  h.deliver({ type: 'webrtc.event' });
  assert.deepEqual(seen, [['one', 'request'], ['two', 'request'], ['two', 'peer']]);
  assert.equal(h.errors.length, 2);
}

// An open the napplet gave up on is closed when its answer comes late: the
// napplet never learned the session, so it must not hold a slot or peers.
{
  const timers = [];
  const h = harness(['shell', 'webrtc'], timers);
  const opened = h.napplet.webrtc.open({ scope: { type: 'room', room: 'late' } });
  const call = h.last('webrtc.open');
  const timeout = timers.find((t) => t.ms === 300000);
  assert.ok(timeout, 'open waits the signing timeout');
  timeout.fn();
  await assert.rejects(opened, /timed out/);
  assert.equal(h.last('webrtc.close'), undefined);
  h.deliver({ type: 'webrtc.open.result', id: call.id, session: { id: 'webrtc-9', state: 'connecting' } });
  const close = h.last('webrtc.close');
  assert.equal(close.sessionId, 'webrtc-9');
  // Once only: a repeat of the late answer closes nothing more.
  h.deliver({ type: 'webrtc.open.result', id: call.id, session: { id: 'webrtc-9', state: 'connecting' } });
  assert.equal(h.posted.filter((m) => m.type === 'webrtc.close').length, 1);
}

// A late refusal closes nothing.
{
  const timers = [];
  const h = harness(['shell', 'webrtc'], timers);
  const opened = h.napplet.webrtc.open({ scope: { type: 'room', room: 'late' } });
  const call = h.last('webrtc.open');
  timers.find((t) => t.ms === 300000).fn();
  await assert.rejects(opened, /timed out/);
  h.deliver({ type: 'webrtc.open.result', id: call.id, error: 'policy denied' });
  assert.equal(h.last('webrtc.close'), undefined);
}

console.log('webrtc binding: ok');
