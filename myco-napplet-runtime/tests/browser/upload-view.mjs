// Run with node upload-view.mjs. Executes the unmodified production shell script
// in a VM; only the DOM and native JSON bridge are supplied by this harness.
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import vm from 'node:vm';

const shell = readFileSync(new URL('../../assets/shell.html', import.meta.url), 'utf8');
function harness() {
  const listeners = new Map();
  const sent = [];
  const child = { postMessage() {} };
  const runtime = { postMessage(raw) { sent.push(JSON.parse(raw)); } };
  const context = vm.createContext({ Blob, btoa, console });
  Object.assign(context, {
    window: { mycoNappletRuntime: runtime, addEventListener(type, listener) {
      listeners.set(type, listener);
    } },
    document: { addEventListener() {}, body: { appendChild() {} },
      createElement() { return { contentWindow: child, setAttribute() {},
        addEventListener() {}, focus() {} }; } },
  });
  vm.runInContext(shell.match(/<script>([\s\S]*?)<\/script>/)[1], context, { filename: 'shell.html' });
  runtime.onmessage({ data: JSON.stringify({ channel: 'shell', action: 'load',
    artifact: '', sandbox: 'allow-scripts' }) });
  sent.length = 0;
  context.dispatch = (data, source = child) => listeners.get('message')({ data, source });
  return { context, sent, run: code => vm.runInContext(code, context) };
}
const flush = () => new Promise(resolve => setImmediate(resolve));
async function check(name, body) {
  await body();
  console.log('PASS: ' + name);
}
function upload(h, expression, extra = '') {
  h.run(`var input = ${expression};
    var request = { data: input, dataBase64: 'forged', dataType: 'forged',
      dataSize: 999, filename: 'keep.bin', ${extra} };
    dispatch({ type: 'upload.upload', id: 'keep-id', request });`);
}
function carried(h) {
  assert.equal(h.sent.length, 1);
  assert.equal(h.sent[0].channel, 'napplet');
  assert.equal(h.sent[0].message.id, 'keep-id');
  const request = h.sent[0].message.request;
  assert.equal(request.filename, 'keep.bin');
  assert.ok(!Object.hasOwn(request, 'data'));
  return request;
}

// Tracer bullet: a bounded view must encode its exact byte range without
// allocating another payload-sized ArrayBuffer via slice.
{
  const h = harness();
  h.run(`
    var backing = new Uint8Array([90, 1, 2, 255, 91]);
    var slices = 0;
    var originalSlice = ArrayBuffer.prototype.slice;
    ArrayBuffer.prototype.slice = function (...args) {
      slices++;
      return originalSlice.apply(this, args);
    };
    dispatch({ type: 'upload.upload', id: 'view', request: {
      data: new DataView(backing.buffer, 1, 3)
    } });
  `);
  await flush();
  assert.equal(h.sent[0].message.request.dataBase64, 'AQL/');
  assert.equal(h.run('slices'), 0, 'typed-view upload must not copy its backing buffer with slice');
  console.log('PASS: offset DataView encodes exact bytes without a backing-buffer slice');
}

await check('multibyte typed views preserve raw bytes, offsets and scrubbed fields', async () => {
  for (const type of ['Uint16Array', 'Int32Array', 'Float64Array', 'BigUint64Array']) {
    const h = harness();
    upload(h, `(() => {
      var bytes = Uint8Array.from({ length: 32 }, (_, i) => i + 128);
      return new ${type}(bytes.buffer, 8, 2);
    })()`);
    const expected = h.run('Array.from(new Uint8Array(input.buffer, input.byteOffset, input.byteLength))');
    await flush();
    assert.deepEqual(carried(h), { filename: 'keep.bin', dataBase64: Buffer.from(expected).toString('base64') });
    assert.equal(h.run('request.data === input && request.dataBase64 === "forged"'), true);
  }
});

await check('empty views and ArrayBuffers encode as empty base64', async () => {
  for (const expression of ['new Uint8Array(0)', 'new DataView(new ArrayBuffer(8), 8, 0)', 'new ArrayBuffer(0)']) {
    const h = harness();
    upload(h, expression);
    await flush();
    assert.equal(carried(h).dataBase64, '');
  }
});

await check('view snapshot precedes immediate and Promise mutations; delivery stays asynchronous', async () => {
  for (const expression of ['new Uint8Array([1, 2, 3])', 'new DataView(new Uint8Array([1, 2, 3]).buffer)',
    'new Uint8Array(new SharedArrayBuffer(3)).fill(1)']) {
    const h = harness();
    upload(h, expression);
    assert.equal(h.sent.length, 0);
    h.run(`new Uint8Array(input.buffer).fill(9);
      Promise.resolve().then(() => new Uint8Array(input.buffer).fill(8));
      dispatch({ type: 'shell.ready' });`);
    assert.equal(h.sent[0].message.type, 'shell.ready');
    await flush();
    assert.equal(h.sent[1].message.request.dataBase64,
      expression.includes('SharedArrayBuffer') ? 'AQEB' : 'AQID');
  }
});

await check('shared backing buffers retain a private snapshot before encoding', async () => {
  const h = harness();
  h.run(`var sharedSlices = 0;
    var sharedSlice = SharedArrayBuffer.prototype.slice;
    SharedArrayBuffer.prototype.slice = function (...args) {
      sharedSlices++;
      return sharedSlice.apply(this, args);
    };`);
  upload(h, 'new Uint8Array(new SharedArrayBuffer(5), 1, 3).fill(4)');
  await flush();
  assert.equal(carried(h).dataBase64, 'BAQE');
  assert.equal(h.run('sharedSlices'), 1, 'concurrent writers require the existing private snapshot');
});

await check('ArrayBuffer retains its existing deferred encoding semantics', async () => {
  const h = harness();
  upload(h, 'new Uint8Array([1, 2, 3]).buffer');
  h.run('new Uint8Array(input).fill(7)');
  await flush();
  assert.equal(carried(h).dataBase64, 'BwcH');
});

await check('Blob bytes and MIME survive while forged transport fields do not', async () => {
  const h = harness();
  upload(h, 'new Blob([new Uint8Array([0, 128, 255])], { type: "image/png" })');
  await flush();
  assert.deepEqual(carried(h), { filename: 'keep.bin', dataType: 'image/png', dataBase64: 'AID/' });
});

await check('failed Blob read and failed encoding still forward a scrubbed request', async () => {
  for (const failure of ['blob', 'encode']) {
    const h = harness();
    if (failure === 'encode') h.context.btoa = () => { throw new Error('encode failure'); };
    upload(h, failure === 'blob'
      ? 'new (class extends Blob { arrayBuffer() { return Promise.reject(new Error("read failure")); } })(["x"], { type: "text/plain" })'
      : 'new Uint8Array([1])');
    await flush();
    assert.deepEqual(carried(h), failure === 'blob'
      ? { filename: 'keep.bin', dataType: 'text/plain' } : { filename: 'keep.bin' });
  }
});

await check('over-cap Blob, ArrayBuffer and views are rejected before reads or encoding', async () => {
  for (const expression of [
    'new (class extends Blob { get size() { return 16777217; } arrayBuffer() { throw new Error("must not read"); } })([])',
    'new ArrayBuffer(16777217)',
    'new Uint8Array(16777217)',
    'new DataView(new ArrayBuffer(16777218), 1, 16777217)',
  ]) {
    const h = harness();
    let encodes = 0;
    h.context.btoa = () => { encodes++; throw new Error('must not encode'); };
    h.run('var slices = 0; ArrayBuffer.prototype.slice = function () { slices++; throw new Error("must not slice"); }');
    // View buffer access is also a read: the cap must be checked first.
    upload(h, `(() => { var value = ${expression};
      if (ArrayBuffer.isView(value)) Object.defineProperty(value, 'buffer', {
        get() { throw new Error('must not access backing buffer'); }
      }); return value; })()`);
    await flush();
    assert.deepEqual(carried(h), { filename: 'keep.bin', dataSize: 16777217 });
    assert.equal(encodes, 0);
    assert.equal(h.run('slices'), 0);
  }
});

await check('exact 16 MiB offset view is accepted without slice; decoded bytes match', async () => {
  const h = harness();
  h.run('var slices = 0; ArrayBuffer.prototype.slice = function () { slices++; throw new Error("copy"); }');
  upload(h, `(() => { var backing = new Uint8Array(16777218);
    backing[0] = 99; backing[1] = 1; backing[16777216] = 255; backing[16777217] = 88;
    return new Uint8Array(backing.buffer, 1, 16777216); })()`);
  await flush();
  const result = carried(h);
  const bytes = Buffer.from(result.dataBase64, 'base64');
  assert.equal(bytes.length, 16777216);
  assert.equal(bytes[0], 1);
  assert.equal(bytes[bytes.length - 1], 255);
  assert.equal(bytes.subarray(1, -1).some(byte => byte !== 0), false);
  assert.equal(h.run('slices'), 0);
  assert.ok(!Object.hasOwn(result, 'dataSize'));
});

await check('non-bytes are scrubbed; unrelated messages and source filtering are unchanged', async () => {
  const h = harness();
  upload(h, '"not bytes"');
  await flush();
  assert.deepEqual(carried(h), { filename: 'keep.bin' });
  h.sent.length = 0;
  h.run(`dispatch({ type: 'upload.upload', request: { data: new Uint8Array([1]) } }, {});
    dispatch({ type: 'shell.ready', request: { dataBase64: 'untouched' } });`);
  await flush();
  assert.deepEqual(h.sent, [{ channel: 'napplet', message: {
    type: 'shell.ready', request: { dataBase64: 'untouched' }
  } }]);
});
