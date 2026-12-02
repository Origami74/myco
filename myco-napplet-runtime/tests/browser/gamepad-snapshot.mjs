// Deterministic allocation/comparison checks against the actual shell reader.
// Run: node --test gamepad-snapshot.mjs
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { runInNewContext } from 'node:vm';
import test from 'node:test';

const shell = readFileSync(new URL('../../assets/shell.html', import.meta.url), 'utf8');
const reader = shell.slice(shell.indexOf('  var gamepadSubscribed = false;'),
  shell.indexOf('  // --- napplet -> shell'));
function harness() {
  const frames = new Map(), listeners = new Map(), states = [];
  const pad = { connected: true, id: 'test', mapping: 'standard', timestamp: 42,
    axes: [0.5], buttons: [{ value: 1, pressed: true }] };
  let next = 0, reads = 0;
  const frame = {};
  function on(type, callback) { listeners.set(type, callback); }
  const context = { frame, document: { visibilityState: 'visible', activeElement: frame,
    hasFocus: () => true, addEventListener: on }, window: { addEventListener: on },
    post: state => states.push(state), navigator: { getGamepads() { reads++; return context.pads; } },
    pads: [null, pad], requestAnimationFrame: callback => { frames.set(++next, callback); return next; },
    cancelAnimationFrame: id => frames.delete(id),
    // The unavailable-reader retry timer; tick() fires it like a frame.
    setTimeout: callback => { frames.set(++next, callback); return next; },
    clearTimeout: id => frames.delete(id) };
  runInNewContext(reader, context);
  runInNewContext(`var counts = { stringify: 0, from: 0 };
    var stringify = JSON.stringify, from = Array.from;
    JSON.stringify = function () { counts.stringify++; return stringify.apply(this, arguments); };
    Array.from = function () { counts.from++; return from.apply(this, arguments); };`, context);
  return { context, pad, frames, states, get reads() { return reads; },
    emit(type, detail) { listeners.get(type)({ detail }); },
    subscribe() { context.setGamepadSubscription(true); },
    tick() { const pending = [...frames.values()]; frames.clear(); pending.forEach(callback => callback()); } };
}

test('connected unchanged frames compare without JSON.stringify or Array.from', () => {
  const h = harness();
  h.emit('myco-host-focus', true);
  h.subscribe();
  h.context.counts.stringify = h.context.counts.from = 0;
  const before = h.states.length, reads = h.reads;
  for (let i = 0; i < 60; i++) h.tick();
  assert.equal(h.reads, reads + 60, 'still sample every display frame');
  assert.equal(h.states.length, before, 'unchanged snapshots are not posted');
  assert.deepEqual({ ...h.context.counts }, { stringify: 0, from: 0 });
  assert.equal(h.context.sampleGamepads(true), h.states.at(-1), 'reuse the detached snapshot itself');
});

function focusedHarness() {
  const h = harness(); h.emit('myco-host-focus', true); h.subscribe(); return h;
}
const plain = value => JSON.parse(JSON.stringify(value));

test('same-object timestamp, axis, button and metadata mutations publish detached snapshots', () => {
  const h = focusedHarness();
  const original = h.states.at(-1);
  for (const mutate of [
    () => h.pad.timestamp++, // Timestamp-only changes remain observable.
    () => { h.pad.axes[0] = -0.75; },
    () => { h.pad.buttons[0].value = 0.25; },
    () => { h.pad.buttons[0].pressed = false; },
    () => { h.pad.buttons[0].touched = true; },
    () => { h.pad.id = 'renamed'; },
    () => { h.pad.mapping = ''; },
    () => { h.pad.axes.push(0.25); },
    () => { h.pad.buttons.push({ value: 0, pressed: false }); },
  ]) {
    const count = h.states.length;
    mutate(); h.tick();
    assert.equal(h.states.length, count + 1);
    h.tick(); assert.equal(h.states.length, count + 1);
  }
  assert.equal(original.pads[1].timestamp, 42);
  assert.deepEqual(plain(original.pads[1].axes), [0.5]);
  assert.deepEqual(plain(original.pads[1].buttons), [{ value: 1, pressed: true, touched: true }]);
  assert.notEqual(h.states.at(-1).pads[1], h.pad);
  assert.notEqual(h.states.at(-1).pads[1].buttons[0], h.pad.buttons[0]);
});

test('comparison uses capped lengths, truncated identifiers and clamped finite values', () => {
  const h = harness();
  Object.assign(h.pad, { id: 'x'.repeat(140), mapping: 'm'.repeat(20), timestamp: -1,
    axes: [NaN, Infinity, -Infinity, 2, -2, ...Array(15).fill(0)],
    buttons: [{ value: 2, pressed: 1 }, { value: NaN, pressed: false, touched: true },
      ...Array.from({ length: 34 }, () => ({ value: -1, pressed: false }))] });
  h.context.pads = [null, h.pad, null, null, null, null, null, null, h.pad];
  h.emit('myco-host-focus', true); h.subscribe();
  const state = h.states.at(-1), pad = state.pads[1];
  assert.equal(state.pads.length, 8);
  assert.equal(pad.id.length, 128); assert.equal(pad.mapping.length, 16);
  assert.equal(pad.timestamp, 0);
  assert.equal(pad.axes.length, 16); assert.equal(pad.buttons.length, 32);
  assert.deepEqual(plain(pad.axes.slice(0, 5)), [0, 0, 0, 1, -1]);
  const count = h.states.length;
  h.pad.id += 'ignored'; h.pad.mapping += 'ignored'; h.pad.timestamp = NaN;
  h.pad.axes[0] = undefined; h.pad.axes[3] = 3; h.pad.axes[16] = 1;
  h.pad.buttons[0].value = 3; h.pad.buttons[32].pressed = true;
  h.context.pads[8] = null;
  h.tick(); assert.equal(h.states.length, count, 'normalized and out-of-cap changes are invisible');
  h.pad.axes.length = 2; h.tick(); assert.equal(h.states.at(-1).pads[1].axes.length, 2);
  h.pad.buttons.length = 1; h.tick(); assert.equal(h.states.at(-1).pads[1].buttons.length, 1);
  h.pad.connected = false; h.tick(); assert.equal(h.states.at(-1).pads[1], null);
  assert.equal(h.frames.size, 0);
  h.context.pads = []; h.emit('gamepaddisconnected');
  assert.equal(h.states.at(-1).pads.length, 0);
});

for (const [name, lose, regain] of [
  ['host', h => h.emit('myco-host-focus', false), h => h.emit('myco-host-focus', true)],
  ['visibility', h => { h.context.document.visibilityState = 'hidden'; h.emit('visibilitychange'); },
    h => { h.context.document.visibilityState = 'visible'; h.emit('visibilitychange'); }],
  ['document', h => { h.context.document.hasFocus = () => false; h.emit('blur'); },
    h => { h.context.document.hasFocus = () => true; h.emit('focus'); }],
  ['iframe', h => { h.context.document.activeElement = {}; h.emit('blur'); },
    h => { h.context.document.activeElement = h.context.frame; h.emit('focus'); }],
]) {
  test(`${name} focus neutralizes immediately and resumes latest input`, () => {
    const h = focusedHarness(); lose(h);
    const neutral = h.states.at(-1);
    assert.equal(neutral.focused, false); assert.equal(neutral.pads[1].timestamp, 0);
    assert.deepEqual(plain(neutral.pads[1].axes), [0]);
    assert.deepEqual(plain(neutral.pads[1].buttons), [{ value: 0, pressed: false, touched: false }]);
    assert.equal(h.frames.size, 0);
    const count = h.states.length;
    h.pad.timestamp = 100; h.pad.axes[0] = -1; h.emit('gamepadconnected');
    assert.equal(h.states.length, count);
    regain(h); assert.equal(h.states.at(-1).pads[1].timestamp, 100);
    assert.equal(h.states.at(-1).pads[1].axes[0], -1); assert.equal(h.frames.size, 1);
  });
}

test('forced subscription refreshes and stop cancels all further reads', () => {
  const h = focusedHarness(); const previous = h.states.at(-1), count = h.states.length;
  h.subscribe(); assert.equal(h.states.length, count + 1);
  assert.notEqual(h.states.at(-1), previous); assert.equal(h.frames.size, 1);
  h.context.setGamepadSubscription(false);
  const reads = h.reads; h.tick(); h.emit('focus'); assert.equal(h.reads, reads);
  h.subscribe(); h.emit('pagehide'); assert.equal(h.frames.size, 0);
});

test('availability and reason transitions are deduplicated and recover', () => {
  const h = focusedHarness();
  const read = h.context.navigator.getGamepads;
  h.context.navigator.getGamepads = () => { throw { name: 'SecurityError' }; };
  h.tick(); assert.equal(h.states.at(-1).reason, 'blocked');
  const count = h.states.length; h.tick(); assert.equal(h.states.length, count);
  delete h.context.navigator.getGamepads; h.tick();
  assert.equal(h.states.at(-1).reason, 'unavailable');
  h.context.navigator.getGamepads = read; h.tick();
  assert.equal(h.states.at(-1).available, true); assert.equal(h.states.at(-1).focused, true);
});

test('unchanged long identifiers compare without allocating truncated strings', () => {
  const h = harness(); h.pad.id = 'x'.repeat(200); h.pad.mapping = 'm'.repeat(30);
  h.emit('myco-host-focus', true); h.subscribe();
  runInNewContext(`var slices = 0, slice = String.prototype.slice;
    String.prototype.slice = function () { slices++; return slice.apply(this, arguments); };`, h.context);
  for (let i = 0; i < 10; i++) h.tick();
  assert.equal(h.context.slices, 0);
});
