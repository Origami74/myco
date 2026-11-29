// node --test resource-materialize.test.mjs — no browser or dependencies.
// RESOURCE_SHELL_PATH can select an unmodified shell for regression comparison.
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import vm from 'node:vm';
import test from 'node:test';

const shellPath = process.env.RESOURCE_SHELL_PATH || new URL('../../assets/shell.html', import.meta.url);
const html = readFileSync(shellPath, 'utf8');
const script = html.match(/<script>([\s\S]*?)<\/script>/)[1];
const SHA = 'ab'.repeat(32);
const BASE = 'https://local.example/private-window-token/';
const BYTES = Uint8Array.of(0, 255, 128, 10, 65);

function harness({ base = BASE, fetcher = async () => new Response(BYTES, {
  headers: { 'Content-Type': 'text/html' },
}) } = {}) {
  const calls = [];
  const reads = { arrayBuffer: 0, blob: 0 };
  const posted = [];
  let receive;
  const runtime = { postMessage() {} };
  const frame = {
    contentWindow: { postMessage(message, origin) {
      assert.equal(origin, '*');
      posted.push(structuredClone(message));
      receive?.();
    } },
    setAttribute() {}, addEventListener() {}, focus() {},
  };
  const window = { mycoNappletRuntime: runtime, addEventListener() {} };
  const document = {
    createElement(tag) { assert.equal(tag, 'iframe'); return frame; },
    body: { appendChild() {} }, addEventListener() {},
  };
  const fetch = async (url, options) => {
    calls.push({ url, options: structuredClone(options) });
    const response = await fetcher(url);
    // Wrap real response body readers; count shell work, not test inspection.
    return {
      ok: response.ok, status: response.status,
      arrayBuffer() { reads.arrayBuffer++; return response.arrayBuffer(); },
      blob() { reads.blob++; return response.blob(); },
    };
  };
  vm.runInNewContext(script, { window, document, fetch, Blob, console }, { filename: String(shellPath) });
  const send = (data) => runtime.onmessage({ data: JSON.stringify(data) });
  send({ channel: 'shell', action: 'load', blobs: base, sandbox: 'allow-scripts', artifact: '<p>napplet</p>' });
  return {
    calls, reads, posted,
    async deliver(message) {
      const delivered = new Promise((resolve) => { receive = resolve; });
      send({ channel: 'napplet', message });
      await delivered;
      return posted.at(-1);
    },
  };
}

const single = (extra = {}) => ({
  type: 'resource.bytes.result', id: 'request-17', url: 'resource:photo',
  blobRef: SHA, mime: 'IMAGE/PNG', ...extra,
});

async function assertBlob(blob, mime, bytes = BYTES) {
  assert.ok(blob instanceof Blob);
  assert.equal(blob.type, mime);
  assert.deepEqual(new Uint8Array(await blob.arrayBuffer()), bytes);
}

test('overlapping resource deliveries share one body read while preserving per-item MIME', async () => {
  let release;
  const gate = new Promise((resolve) => { release = resolve; });
  const h = harness({ fetcher: async () => {
    await gate;
    return new Response(BYTES);
  } });
  const delivery = h.deliver({
    type: 'resource.bytesMany.result', id: 'batch-flight',
    items: [
      { url: 'resource:a', ok: true, blobRef: SHA, mime: 'image/png' },
      { url: 'resource:b', ok: true, blobRef: SHA, mime: 'text/plain' },
      { url: 'resource:c', ok: true, blobRef: SHA, mime: 'image/png' },
    ],
  });
  try {
    assert.equal(h.calls.length, 1, 'one local fetch for the overlapping content hash');
  } finally {
    release();
  }
  const result = await delivery;
  assert.deepEqual(result.items.map((item) => item.url), ['resource:a', 'resource:b', 'resource:c']);
  await assertBlob(result.items[0].blob, 'image/png');
  await assertBlob(result.items[1].blob, 'text/plain');
  await assertBlob(result.items[2].blob, 'image/png');
  assert.deepEqual(h.reads, { arrayBuffer: 0, blob: 1 });
});

test('settled resource bodies are not cached across later deliveries', async () => {
  const h = harness();
  await assertBlob((await h.deliver(single())).blob, 'image/png');
  await assertBlob((await h.deliver(single({ id: 'later' }))).blob, 'image/png');
  assert.equal(h.calls.length, 2);
  assert.equal(h.reads.blob, 2);
});

for (const failure of ['fetch', 'status', 'body']) {
  test(`shared ${failure} failure reaches all items and permits a fresh retry`, async () => {
    let release;
    const gate = new Promise((resolve) => { release = resolve; });
    let attempt = 0;
    const h = harness({ fetcher: async () => {
      if (++attempt > 1) return new Response(BYTES);
      await gate;
      if (failure === 'fetch') throw new Error('offline');
      if (failure === 'status') return new Response(null, { status: 404 });
      return { ok: true, status: 200, blob: async () => { throw new Error('read failed'); } };
    } });
    const delivery = h.deliver({ type: 'resource.bytesMany.result', id: 'failed-batch', items: [
      { url: 'first', ok: true, blobRef: SHA, mime: 'image/png' },
      { url: 'second', ok: true, blobRef: SHA, mime: 'text/plain' },
    ] });
    try { assert.equal(h.calls.length, 1); } finally { release(); }
    const result = await delivery;
    assert.deepEqual(result.items, [
      { url: 'first', ok: false, error: 'not-found' },
      { url: 'second', ok: false, error: 'not-found' },
    ]);
    await assertBlob((await h.deliver(single({ id: 'retry' }))).blob, 'image/png');
    assert.equal(h.calls.length, 2);
  });
}

test('resource result preserves bytes, runtime MIME and id without ArrayBuffer consumption', async () => {
  const h = harness();
  const input = single();
  const result = await h.deliver(input);
  const { blob, ...metadata } = result;
  const { blobRef, ...expected } = input;
  assert.deepEqual(metadata, expected);
  assert.equal(Object.hasOwn(result, 'blobRef'), false);
  await assertBlob(blob, 'image/png');
  assert.deepEqual(h.calls, [{ url: BASE + SHA, options: { cache: 'no-store' } }]);
  assert.deepEqual(h.reads, { arrayBuffer: 0, blob: 1 });
});

// Compare to the former Blob constructor's MIME rules, not HTTP headers.
for (const [label, mime] of [
  ['missing', undefined], ['empty', ''], ['uppercase', 'IMAGE/SVG+XML'],
  ['parameters', 'Text/Plain; Charset=UTF-8'], ['spaces', ' text/plain '],
  ['control character', 'text/plain\n'], ['non-ASCII', 'image/é'],
  ['null', null], ['number', 17], ['object', {}],
]) {
  test(`runtime MIME matches Blob constructor: ${label}`, async () => {
    const h = harness();
    const input = single({ mime });
    if (mime === undefined) delete input.mime;
    const result = await h.deliver(input);
    const type = typeof mime === 'string' ? mime : 'application/octet-stream';
    await assertBlob(result.blob, new Blob([BYTES], { type }).type);
    assert.equal(result.id, input.id);
    assert.equal(Object.hasOwn(result, 'blobRef'), false);
  });
}

test('empty response body remains an empty Blob with runtime MIME', async () => {
  const h = harness({ fetcher: async () => new Response(null) });
  const result = await h.deliver(single());
  await assertBlob(result.blob, 'image/png', new Uint8Array());
});

const failureCases = [
  ['missing base', { base: null }, {}, 0],
  ['empty base', { base: '' }, {}, 0],
  ['missing SHA', {}, { blobRef: undefined }, 0],
  ['non-string SHA', {}, { blobRef: 17 }, 0],
  ['short SHA', {}, { blobRef: 'ab' }, 0],
  ['uppercase SHA', {}, { blobRef: SHA.toUpperCase() }, 0],
  ['non-hex SHA', {}, { blobRef: 'z'.repeat(64) }, 0],
  ['path traversal SHA', {}, { blobRef: '../' + SHA }, 0],
  ['non-OK response', { fetcher: async () => new Response('no', { status: 404 }) }, {}, 1],
  ['rejected fetch', { fetcher: async () => { throw new Error('offline'); } }, {}, 1],
  ['rejected body read', { fetcher: async () => ({
    ok: true, status: 200,
    // Both readers reject so the same failure mapping is characterized on baseline.
    arrayBuffer: async () => { throw new Error('body unavailable'); },
    blob: async () => { throw new Error('body unavailable'); },
  }) }, {}, 1],
];

for (const [label, options, extra, count] of failureCases) {
  test(`single failure mapping: ${label}`, async () => {
    const h = harness(options);
    assert.deepEqual(await h.deliver(single(extra)), {
      type: 'resource.bytes.error', id: 'request-17', error: 'not-found',
      message: 'the blob went missing before it could be delivered',
    });
    assert.equal(h.calls.length, count);
    if (count === 0 || label === 'non-OK response' || label === 'rejected fetch') {
      assert.deepEqual(h.reads, { arrayBuffer: 0, blob: 0 });
    }
  });
  test(`bytesMany failure mapping: ${label}`, async () => {
    const h = harness(options);
    const item = { url: 'resource:missing', ok: true, blobRef: SHA, ...extra };
    const result = await h.deliver({ type: 'resource.bytesMany.result', id: 'batch-failure', items: [item] });
    // bytesMany deliberately passes through items with no string blobRef.
    const expected = typeof item.blobRef === 'string'
      ? { url: item.url, ok: false, error: 'not-found' }
      : JSON.parse(JSON.stringify(item));
    assert.deepEqual(result, { type: 'resource.bytesMany.result', id: 'batch-failure', items: [expected] });
    assert.equal(h.calls.length, typeof item.blobRef === 'string' ? count : 0);
  });
}

test('bytesMany preserves input order and mixed results despite reverse completion', async () => {
  const secondSHA = 'cd'.repeat(32);
  let releaseFirst;
  const firstReady = new Promise((resolve) => { releaseFirst = resolve; });
  const completions = [];
  const h = harness({ fetcher: async (url) => {
    if (url === BASE + SHA) {
      await firstReady;
      completions.push('first');
      return new Response(BYTES, { headers: { 'Content-Type': 'text/html' } });
    }
    completions.push('last');
    releaseFirst();
    return new Response('last', { headers: { 'Content-Type': 'text/html' } });
  } });
  const items = [
    { url: 'first', ok: true, blobRef: SHA, mime: 'IMAGE/PNG', size: BYTES.length },
    { url: 'already-failed', ok: false, error: 'denied' },
    null,
    { url: 'invalid', ok: true, blobRef: 'invalid', mime: 'text/plain' },
    { url: 'last', ok: true, blobRef: secondSHA, mime: '' },
  ];
  const result = await h.deliver({ type: 'resource.bytesMany.result', id: 'batch-17', items, extra: 'retained' });
  assert.deepEqual(completions, ['last', 'first']);
  assert.equal(result.type, 'resource.bytesMany.result');
  assert.equal(result.id, 'batch-17');
  assert.equal(result.extra, 'retained');
  assert.equal(result.items.length, 5);
  const { blob: firstBlob, ...firstMeta } = result.items[0];
  assert.deepEqual(firstMeta, { url: 'first', ok: true, mime: 'IMAGE/PNG', size: BYTES.length });
  await assertBlob(firstBlob, 'image/png');
  assert.deepEqual(result.items.slice(1, 4), [items[1], null, { url: 'invalid', ok: false, error: 'not-found' }]);
  const { blob: lastBlob, ...lastMeta } = result.items[4];
  assert.deepEqual(lastMeta, { url: 'last', ok: true, mime: '' });
  await assertBlob(lastBlob, '', new TextEncoder().encode('last'));
  assert.deepEqual(h.calls, [SHA, secondSHA].map((sha) => ({ url: BASE + sha, options: { cache: 'no-store' } })));
});

for (const items of [undefined, null, {}, []]) {
  test(`bytesMany empty/non-array items: ${JSON.stringify(items)}`, async () => {
    const h = harness();
    assert.deepEqual(await h.deliver({ type: 'resource.bytesMany.result', id: 'empty', items }), {
      type: 'resource.bytesMany.result', id: 'empty', items: [],
    });
    assert.equal(h.calls.length, 0);
  });
}

test('unrelated runtime messages pass through without fetching', async () => {
  const h = harness();
  const message = { type: 'resource.bytes.error', id: 'upstream', error: 'denied' };
  assert.deepEqual(await h.deliver(message), message);
  assert.equal(h.calls.length, 0);
});
