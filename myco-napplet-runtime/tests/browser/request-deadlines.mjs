// Exercise the shipped Myco supplement, not a copy of its scheduler.
// node --test myco-napplet-runtime/tests/browser/request-deadlines.mjs
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import vm from 'node:vm';
import test from 'node:test';

// Override only for replaying this suite against an archived baseline asset.
const source = readFileSync(process.env.MYCO_PRELUDE_PATH || new URL('../../assets/myco-prelude.js', import.meta.url), 'utf8');
const vendoredSource = readFileSync(new URL('../../assets/vendor/napplet-shim-prelude.global.js', import.meta.url), 'utf8');

function harness() {
  let now = 0, serial = 0, fired = 0, fail = false;
  const timers = new Map(), posted = [], listeners = [];
  const parent = { postMessage(message) {
    if (fail) throw new Error('transport failed');
    posted.push(structuredClone(message));
  } };
  const window = {
    parent,
    addEventListener(type, fn) { if (type === 'message') listeners.push(fn); },
  };
  const context = vm.createContext({
    window, crypto, console, TextDecoder, Uint8Array, decodeURIComponent,
    performance: { now: () => now },
    setTimeout(fn, ms) {
      const id = ++serial;
      timers.set(id, { fn, at: now + Math.max(0, Number(ms) | 0) });
      return id;
    },
    clearTimeout(id) { timers.delete(id); },
  });
  const domains = ['neighbor', 'outbox', 'local', 'resource', 'upload', 'fs', 'intent', 'cvm'];
  vm.runInContext(vendoredSource, context);
  context.NappletShimPrelude.install({ domains });
  vm.runInContext(source, context);
  context.MycoPrelude.install({ domains });
  function fireDue() {
    let turns = 0;
    while (true) {
      const due = [...timers].filter(([, t]) => t.at <= now).sort((a, b) => a[1].at - b[1].at)[0];
      if (!due) return;
      assert.ok(++turns < 10000, 'timer callback must not spin');
      timers.delete(due[0]);
      fired++;
      due[1].fn();
    }
  }
  return {
    napplet: window.napplet, timers, posted,
    get fired() { return fired; },
    get now() { return now; },
    get armedAt() { return [...timers.values()].map(t => t.at).sort((a, b) => a - b); },
    advance(ms) { now += ms; fireDue(); },
    // A background WebView may not run its timer until well after it was due.
    sleep(ms) { now += ms; },
    wake: fireDue,
    failPosts(value) { fail = value; },
    deliver(data, source = parent) { listeners.forEach(fn => fn({ source, data })); },
    answer(message, fields = {}) { this.deliver({ type: message.type + '.result', id: message.id, ...fields }); },
  };
}

function observe(promise) {
  const state = { settled: false };
  state.done = promise.then(
    value => Object.assign(state, { settled: true, value }),
    error => Object.assign(state, { settled: true, error }),
  );
  return state;
}
const flush = async () => { await Promise.resolve(); await Promise.resolve(); };

test('an unused supplement stays timer-free', () => {
  const h = harness();
  h.advance(1_000_000);
  assert.equal(h.timers.size, 0);
  assert.equal(h.fired, 0);
});

test('all three request paths share one timer and expire a burst in two batches', async () => {
  const h = harness(), short = [], long = [];
  for (let i = 0; i < 100; i++) {
    short.push(observe(h.napplet.neighbor.list()));
    long.push(observe(h.napplet.outbox.publish({ kind: 1, content: '' })));
    long.push(observe(h.napplet.local.publish({ kind: 1, content: '' })));
  }
  assert.equal(h.posted.length, 300, 'requests still post immediately');
  assert.equal(h.timers.size, 1, 'one native timer across neighbor, outbox and requester');
  assert.deepEqual(h.armedAt, [30_000]);
  h.advance(29_999);
  await flush();
  assert.ok(short.every(p => !p.settled));
  h.advance(1);
  await Promise.all(short.map(p => p.done));
  assert.ok(short.every(p => p.error?.message === 'neighbor.list timed out'));
  assert.ok(long.every(p => !p.settled), 'signing/picker time budget is preserved');
  assert.equal(h.fired, 1, 'one callback expires the whole short burst');
  assert.deepEqual(h.armedAt, [300_000]);
  h.advance(270_000);
  await Promise.all(long.map(p => p.done));
  assert.ok(long.every(p => /timed out$/.test(p.error?.message)));
  assert.equal(h.fired, 2);
  assert.equal(h.timers.size, 0, 'no upkeep tick after the final expiry');
});

test('earlier requests preempt, replies rearm to the next live deadline, duplicates do nothing', async () => {
  const h = harness();
  const cvm = observe(h.napplet.cvm.request('s', {}, { timeoutMs: 120_000 }));
  const cvmMessage = h.posted.at(-1);
  assert.deepEqual(h.armedAt, [125_000], 'runtime timeout plus CVM slack');
  h.advance(10_000);
  const neighbor = observe(h.napplet.neighbor.list());
  const neighborMessage = h.posted.at(-1);
  assert.deepEqual(h.armedAt, [40_000]);
  h.answer(neighborMessage, { neighborhoods: ['n'] });
  await neighbor.done;
  assert.deepEqual(Array.from(neighbor.value), ['n']);
  assert.deepEqual(h.armedAt, [125_000], 'removed head leaves no obsolete wake');
  h.answer(neighborMessage, { error: 'duplicate' });
  h.advance(114_999);
  await flush();
  assert.equal(cvm.settled, false);
  h.answer(cvmMessage, { message: null });
  await cvm.done;
  assert.equal(cvm.value, null);
  assert.equal(h.timers.size, 0);
  h.advance(1_000_000);
  assert.equal(h.fired, 0, 'all requests answered: no timeout callback at all');
});

test('normal and error responses cancel every bridge path without changing results', async () => {
  const h = harness();
  const calls = [
    [() => h.napplet.neighbor.info(), { info: { name: 'nearby' } }, v => assert.equal(v.name, 'nearby')],
    [() => h.napplet.outbox.publish({}), { ok: true, eventId: 'e' }, v => assert.equal(v.eventId, 'e')],
    [() => h.napplet.resource.keep('blossom:x'), {}, v => assert.equal(v, true)],
    [() => h.napplet.upload.upload({}), { error: 'denied' }],
    [() => h.napplet.fs.pickFile(), { error: 'cancelled' }],
    [() => h.napplet.intent.handlers(), { handlers: [] }, v => assert.equal(v.length, 0)],
  ];
  for (const [call, fields, check] of calls) {
    const p = observe(call()), message = h.posted.at(-1);
    h.answer(message, fields);
    await p.done;
    if (check) check(p.value);
    else assert.equal(p.error?.message, fields.error);
    assert.equal(h.timers.size, 0, message.type);
  }
});

test('post failures release deadlines in every request implementation', async () => {
  const h = harness();
  h.failPosts(true);
  for (const call of [
    () => h.napplet.neighbor.list(),
    () => h.napplet.outbox.publish({}),
    () => h.napplet.local.publish({}),
  ]) {
    const p = observe(call());
    await p.done;
    assert.equal(p.error?.message, 'transport failed');
    assert.equal(h.timers.size, 0, 'a rejected send must leave no timeout behind');
  }
  h.failPosts(false);
  const p = observe(h.napplet.neighbor.list());
  h.answer(h.posted.at(-1), { neighborhoods: [] });
  await p.done;
  h.advance(1_000_000);
  assert.equal(h.fired, 0);
});

test('staggered deadlines never expire early and late replies cannot resurrect them', async () => {
  const h = harness();
  const first = observe(h.napplet.neighbor.list()), firstMessage = h.posted.at(-1);
  h.advance(1234);
  const second = observe(h.napplet.neighbor.peers('n'));
  assert.equal(h.timers.size, 1);
  h.advance(28_766);
  await first.done;
  assert.equal(first.error?.message, 'neighbor.list timed out');
  await flush();
  assert.equal(second.settled, false);
  h.answer(firstMessage, { neighborhoods: ['late'] });
  assert.deepEqual(h.armedAt, [31_234]);
  h.advance(1233);
  await flush();
  assert.equal(second.settled, false);
  h.advance(1);
  await second.done;
  assert.equal(second.error?.message, 'neighbor.peers timed out');
  assert.equal(h.timers.size, 0);
});

test('a delayed WebView timer drains every overdue deadline in one callback', async () => {
  const h = harness();
  const requests = [observe(h.napplet.neighbor.list())];
  h.advance(1000);
  requests.push(observe(h.napplet.local.publish({})));
  requests.push(observe(h.napplet.cvm.request('s', {}, { timeoutMs: 120_000 })));
  h.sleep(400_000);
  h.wake();
  await Promise.all(requests.map(p => p.done));
  assert.ok(requests.every(p => p.error));
  assert.equal(h.fired, 1);
  assert.equal(h.timers.size, 0);
});

test('cancelling a non-head deadline does not churn the native timer', async () => {
  const h = harness();
  const short = observe(h.napplet.neighbor.list());
  const timer = [...h.timers.keys()][0];
  const long = observe(h.napplet.outbox.publish({}));
  h.answer(h.posted.at(-1), { ok: false, error: 'denied' });
  await long.done;
  assert.equal([...h.timers.keys()][0], timer);
  h.advance(30_000);
  await short.done;
  assert.equal(h.timers.size, 0);
});

test('mixed deadline insertion, arbitrary cancellation and expiry match a reference model', async () => {
  const h = harness(), entries = [];
  let seed = 0x5eed;
  const random = n => {
    seed = (Math.imul(seed, 1664525) + 1013904223) >>> 0;
    return Math.floor((seed / 0x100000000) * n);
  };
  for (let step = 0; step < 1200; step++) {
    const active = entries.filter(e => !e.finished);
    const action = random(4);
    if (action < 2 || !active.length) {
      const ms = 1 + random(120_000);
      const state = observe(h.napplet.cvm.request('server', {}, { timeoutMs: ms }));
      entries.push({ at: h.now + ms + 5000, state, message: h.posted.at(-1) });
    } else if (action === 2) {
      const entry = active[random(active.length)];
      h.answer(entry.message, { message: { answer: step } });
      await entry.state.done;
      assert.equal(entry.state.value.answer, step);
      entry.finished = true;
      entry.answered = true;
    } else {
      h.advance(random(8000));
    }
    await flush();
    for (const entry of entries) {
      if (!entry.finished && entry.at <= h.now) {
        assert.equal(entry.state.error?.message, 'cvm.request timed out');
        entry.finished = true;
      } else if (!entry.finished) assert.equal(entry.state.settled, false);
    }
    const remaining = entries.filter(e => !e.finished);
    assert.deepEqual(h.armedAt, remaining.length ? [Math.min(...remaining.map(e => e.at))] : [],
      `one earliest-deadline timer after operation ${step}`);
  }
  h.advance(1_000_000);
  await Promise.all(entries.map(e => e.state.done));
  assert.equal(h.timers.size, 0);
  assert.ok(entries.some(e => e.answered));
  assert.ok(entries.some(e => !e.answered));
});

test('fractional monotonic time never truncates a later deadline into an early expiry', async () => {
  const h = harness();
  const first = observe(h.napplet.neighbor.list()), firstMessage = h.posted.at(-1);
  h.sleep(0.25);
  const second = observe(h.napplet.neighbor.list());
  h.answer(firstMessage, { neighborhoods: [] });
  await first.done;
  h.advance(29_999.75);
  await flush();
  assert.equal(second.settled, false);
  h.advance(0.25);
  await second.done;
  assert.equal(second.error?.message, 'neighbor.list timed out');
  assert.equal(h.fired, 1);
  assert.equal(h.timers.size, 0);
});

test('foreign or unknown responses cannot cancel a live deadline', async () => {
  const h = harness();
  const p = observe(h.napplet.neighbor.list()), message = h.posted.at(-1);
  h.deliver({ type: 'neighbor.list.result', id: message.id, neighborhoods: [] }, {});
  h.deliver({ type: 'neighbor.list.result', id: 'unknown', neighborhoods: [] });
  await flush();
  assert.equal(p.settled, false);
  assert.equal(h.timers.size, 1);
  h.advance(30_000);
  await p.done;
  assert.equal(p.error?.message, 'neighbor.list timed out');
});
