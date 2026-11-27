// Deterministic scheduling checks against the actual shell reader, without a browser.
// Run: node --test gamepad-scheduling.mjs
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { runInNewContext } from 'node:vm';
import test from 'node:test';

const shell = readFileSync(new URL('../../assets/shell.html', import.meta.url), 'utf8');
const reader = shell.slice(shell.indexOf('  var gamepadSubscribed = false;'),
  shell.indexOf('  // --- napplet -> shell'));

function harness() {
  const frames = new Map(), timers = new Map(), listeners = new Map(), states = [];
  let next = 0, reads = 0, error = 'SecurityError';
  const frame = {};
  const document = { visibilityState: 'visible', activeElement: frame, hasFocus: () => true,
    addEventListener: on };
  function on(type, callback) { listeners.set(type, callback); }
  const context = { frame, document, window: { addEventListener: on }, post: state => states.push(state),
    navigator: { getGamepads() {
      reads++;
      if (error) throw { name: error };
      return [{ connected: true, id: 'test', mapping: 'standard', timestamp: reads,
        axes: [0.5], buttons: [{ value: 1, pressed: true }] }];
    } },
    requestAnimationFrame: callback => { frames.set(++next, callback); return next; },
    cancelAnimationFrame: id => frames.delete(id),
    setTimeout: (callback, delay) => { timers.set(++next, { callback, delay }); return next; },
    clearTimeout: id => timers.delete(id) };
  runInNewContext(reader, context);
  return { context, document, frames, timers, states,
    get reads() { return reads; },
    set error(value) { error = value; },
    emit(type, detail) { listeners.get(type)({ detail }); },
    subscribe(value = true) { context.setGamepadSubscription(value); },
    frame() { const pending = [...frames.values()]; frames.clear(); pending.forEach(callback => callback()); },
    retry() { const [id, timer] = timers.entries().next().value; timers.delete(id); timer.callback(); } };
}

test('unavailable reader sleeps while host is inactive', () => {
  const h = harness();
  h.subscribe();
  assert.equal(h.reads, 1);
  assert.equal(h.states.at(-1).reason, 'blocked');
  assert.equal(h.frames.size, 0, 'inactive failure must not schedule animation frames');
  assert.equal(h.timers.size, 0, 'inactive failure must not schedule retries');
});

test('focused failures use one slow retry and recover to display-frame cadence', () => {
  const h = harness();
  h.subscribe();
  h.emit('myco-host-focus', true);
  assert.equal(h.frames.size, 0, 'focused failure must not retry every display frame');
  assert.equal(h.timers.size, 1);
  assert.equal([...h.timers.values()][0].delay, 1000);
  h.retry();
  assert.equal(h.timers.size, 1, 'persistent failures retain only one retry');
  assert.equal(h.states.at(-1).reason, 'blocked');
  h.error = 'NotSupportedError';
  h.retry();
  assert.equal(h.states.at(-1).reason, 'unavailable');
  h.error = null;
  h.retry();
  assert.equal(h.states.at(-1).focused, true);
  assert.equal(h.timers.size, 0);
  assert.equal(h.frames.size, 1);
  const before = h.reads;
  h.frame();
  assert.equal(h.reads, before + 1);
  assert.equal(h.frames.size, 1);
});

for (const [name, loseFocus, regainFocus] of [
  ['host inactive', h => h.emit('myco-host-focus', false), h => h.emit('myco-host-focus', true)],
  ['hidden document', h => { h.document.visibilityState = 'hidden'; h.emit('visibilitychange'); },
    h => { h.document.visibilityState = 'visible'; h.emit('visibilitychange'); }],
  ['browser unfocused', h => { h.document.hasFocus = () => false; h.emit('blur'); },
    h => { h.document.hasFocus = () => true; h.emit('focus'); }],
  ['iframe unfocused', h => { h.document.activeElement = {}; h.emit('blur'); },
    h => { h.document.activeElement = h.context.frame; h.emit('focus'); }],
]) {
  test(`pending retry sleeps when ${name}, focus recovery reads immediately`, () => {
    const h = harness();
    h.subscribe();
    h.emit('myco-host-focus', true);
    assert.equal(h.timers.size, 1);
    loseFocus(h);
    assert.equal(h.timers.size, 0);
    assert.equal(h.frames.size, 0);
    const before = h.reads;
    h.frame();
    assert.equal(h.reads, before);
    h.error = null;
    regainFocus(h);
    assert.equal(h.reads, before + 1);
    assert.equal(h.states.at(-1).focused, true);
    assert.equal(h.frames.size, 1);
  });
}

for (const event of ['gamepadconnected', 'gamepaddisconnected', 'focus', 'visibilitychange']) {
  test(`${event} recovers immediately without waiting for the retry`, () => {
    const h = harness();
    h.subscribe();
    h.emit('myco-host-focus', true);
    h.error = null;
    const before = h.reads;
    h.emit(event);
    assert.equal(h.reads, before + 1);
    assert.equal(h.timers.size, 0);
    assert.equal(h.frames.size, 1);
    assert.equal(h.states.at(-1).focused, true);
  });
}

for (const stop of ['unsubscribe', 'pagehide']) {
  test(`${stop} cancels retry and prevents event-driven reads`, () => {
    const h = harness();
    h.subscribe();
    h.emit('myco-host-focus', true);
    if (stop === 'unsubscribe') h.subscribe(false);
    else h.emit('pagehide');
    assert.equal(h.timers.size, 0);
    assert.equal(h.frames.size, 0);
    const before = h.reads;
    h.emit('gamepadconnected');
    assert.equal(h.reads, before);
  });
}

test('missing native reader recovers on focus and repeated subscriptions keep only one retry', () => {
  const h = harness();
  const read = h.context.navigator.getGamepads;
  delete h.context.navigator.getGamepads;
  h.subscribe();
  assert.equal(h.states.at(-1).reason, 'unavailable');
  assert.equal(h.frames.size, 0);
  assert.equal(h.timers.size, 0);
  h.emit('myco-host-focus', true);
  h.subscribe();
  h.subscribe();
  assert.equal(h.timers.size, 1);
  h.context.navigator.getGamepads = read;
  h.error = null;
  h.emit('focus');
  assert.equal(h.states.at(-1).focused, true);
  assert.equal(h.timers.size, 0);
  assert.equal(h.frames.size, 1);
});
