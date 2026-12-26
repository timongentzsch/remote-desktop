// Exercise the real Rust packetizer and the page's joiner together. No server or browser required.
import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { mkdtempSync, readFileSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

const page = ['shared', 'video', 'session'].map(name => readFileSync(new URL(`../client/${name}.js`, import.meta.url), 'utf8')).join('\n');
const section = (a, b) => page.slice(page.indexOf(a), page.indexOf(b, page.indexOf(a)));
let transport;
const browser = { WebTransport: class { constructor() { return transport; } } };
const { pieceJoiner, PAIRED, datagramPath, DATAGRAM_BACKLOG, HEAD, DATA, TAG_HEAD, MAX_GRACE, NOTHING } = Function('window', 'location', 'WebTransport',
  section('const PADDING =', 'const AVC =') + section('const PAIRED =', '// ---- Video ----') + section('// Change the kind on each', '// ---- Sound')
  + '\nreturn { pieceJoiner, PAIRED, datagramPath, DATAGRAM_BACKLOG, HEAD, DATA, TAG_HEAD, MAX_GRACE, NOTHING }')(browser, { hostname: 'test' }, browser.WebTransport);

function fixtures() {
  const dir = mkdtempSync(join(tmpdir(), 'paired-check-'));
  const binary = join(dir, process.platform === 'win32' ? 'cut.exe' : 'cut');
  try {
    execFileSync('rustc', ['--edition=2024', '-', '-o', binary], {
      cwd: new URL('../native/src/', import.meta.url),
      input: `
        mod ws { pub const VIDEO: u8 = 9; }
        mod fec;
        fn main() {
            let mut prev = Vec::new();
            for (n, len) in [16, 97, 110, 119, 2700, 97].into_iter().enumerate() {
                let mut data: Vec<_> = (0..len).map(|i| (i * 73 + n) as u8).collect();
                data[0] = ws::VIDEO;
                data[12] = u8::from(n != 0);
                let mut packets = fec::cut_uep(n as u32, &data, fec::HEAD + 40, 0.02, 0., 1);
                fec::pair(&mut prev, &mut packets);
                println!("[{:?},{:?}]", data, packets);
            }
        }`,
    });
    return execFileSync(binary, { encoding: 'utf8' }).trim().split('\n').map(line => JSON.parse(line));
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}
const fixturesById = fixtures();
const [[, config], [, a], [, b], [, c], [, large], [, fresh]] = fixturesById;
const original = packets => packets.slice(0, packets[0][10]);
const shared = packets => packets.find(packet => packet[12] & PAIRED);
assert.ok(shared(b) && shared(c));
assert.ok(!shared(a) && !shared(large) && !shared(fresh));
const seen = [];
const stream = pieceJoiner(bytes => seen.push([...bytes]), () => assert.fail('Unexpected gap'));
const feed = packets => packets.forEach(packet => stream.take(Uint8Array.from(packet)));
function check(packets, count) {
  seen.length = 0;
  stream.restart(0);
  feed([config[0], ...packets]);
  assert.deepEqual(seen, fixturesById.slice(0, count).map(([data]) => data));
}
const A = original(a), B = original(b), C = original(c);
stream.restart(0);
feed([...A, config[0], ...B]);  // a delta frame overtook the reset
assert.deepEqual(seen, fixturesById.slice(0, 3).map(([data]) => data));
check([...A, shared(b), ...B.slice(1)], 3);
check([...A, ...B.slice(1), shared(b)], 3);  // previous piece already delivered
check([...A.slice(1), ...B, shared(b)], 3);  // shared spare arrives last
check([shared(b), shared(b), ...B, ...A.slice(1)], 3);  // reordered and duplicated
check([...A, ...C, shared(b), B[0], shared(c)], 4);  // middle piece needs both neighbours
check([...A.slice(1), shared(b), ...B.slice(1), shared(c), ...C], 4);  // two repairs
// Exercise every combination of missing originals with the ordinary and shared rows together.
for (const x of A) for (const y of B) {
  check([x, a.at(-1), shared(b), ...B.filter(p => p !== y), b.at(-1)], 3);
  check([...A.filter(p => p !== x), a.at(-1), shared(b), b.at(-1), y], 3);
}
check([...A, ...B, ...C, ...large, ...fresh], 6);  // multi-block boundary
// Compare arrival-order decoding to the equations available after all packets arrive.
let seed = 91827;
const random = () => (seed = (Math.imul(seed, 1664525) + 1013904223) >>> 0) / 2 ** 32;
for (let trial = 0; trial < 20000; trial++) {
  const received = [a, b, c].map(part => part.filter(() => random() > .45));
  const packets = received.flatMap(part => part.flatMap(p => random() > .8 ? [p, p] : [p]));
  const shuffled = packets.map(p => [random(), p]).sort(([x], [y]) => x - y).map(([, p]) => p);
  const need = [A, B, C].map((part, i) => part.length - received[i].length + Number(!!shared(received[i])));
  const links = received.map(shared);
  for (let pass = 0; pass < 2; pass++) {
    for (const i of [1, 2]) {
      if (!links[i] || (need[i] > 0) === (need[i - 1] > 0)) continue;
      need[need[i] > 0 ? i : i - 1]--;
      links[i] = null;
    }
  }
  const gap = need.findIndex(n => n > 0);
  check(shuffled, 1 + (gap < 0 ? need.length : gap));
}
check([...A.slice(1), shared(b), ...B.slice(1)], 1);  // insufficient equations
stream.restart(5);
feed([...a, ...b, ...c]);
assert.equal(seen.length, 1);
stream.close();
// Give each joiner one reorder deadline. The same fixture tests both sides of a path reset.
function packet(number, after) {
  const bytes = Uint8Array.from(config[0]);
  const view = new DataView(bytes.buffer);
  view.setUint32(1, number);
  if (after !== undefined) {
    bytes[HEAD] = DATA;
    view.setUint32(HEAD + TAG_HEAD, after);
  }
  return bytes;
}
async function gap(packets, expected, restart) {
  const seen = [];
  const reports = [];
  const joiner = pieceJoiner(bytes => seen.push([...bytes]), () => reports.push(joiner.status()[1]));
  const feed = packets => packets.forEach(p => joiner.take(Uint8Array.from(p)));
  feed([config[0]]);
  if (restart !== undefined) joiner.restart(restart);
  feed(packets);
  await new Promise(resolve => setTimeout(resolve, MAX_GRACE * 2));
  assert.deepEqual(reports, [expected]);
  assert.equal(joiner.status()[1], expected);
  joiner.close();
  return { seen, feed };
}
// A decoder reset already in the queue fills the gap before reporting it.
assert.equal((await gap([packet(2)], NOTHING)).seen.length, 2);
const late = await gap(B, 1);
late.feed([...A, ...A]);
assert.deepEqual(late.seen, fixturesById.slice(0, 3).map(([data]) => data));
for (const first of [0, 1]) {
  const { seen, feed } = await gap(B, first, first);
  assert.equal(seen.length, 1);
  feed([packet(1)]);
  assert.deepEqual(seen.slice(1), [fixturesById[0][0], fixturesById[2][0]]);
}
// A reset invalidates earlier frames and is itself a valid recovery reference.
const reset = await gap([...A, packet(2), ...C, packet(5, 1)], 4);
assert.equal(reset.seen.length, 4);
reset.feed([packet(6, 2)]);
assert.equal(reset.seen.length, 5);
// Two incomplete neighbours cannot unlock each other.
assert.equal((await gap([...A.slice(1), shared(b), ...B.slice(1)], 1)).seen.length, 1);
// Where packets keep overtaking each other, the joiner learns to wait instead of asking for each again.
{
  const reports = [], unknown = 999, wait = ms => new Promise(done => setTimeout(done, ms));
  const joiner = pieceJoiner(() => {}, () => { if (joiner.status()[1] !== NOTHING) reports.push(joiner.status()[1]); });
  joiner.take(Uint8Array.from(config[0]));
  for (let number = 1; number < 20; number += 2) {
    joiner.take(packet(number + 1, unknown));
    await wait(12);
    joiner.take(packet(number, unknown));
  }
  assert.equal(joiner.status()[0], 20);
  assert(reports.length > 0 && reports.length < 5, `${reports.length} of 10 late packets were asked for again`);
  joiner.close();
}
// Both browser APIs must set the receive queue and carry status. A late read after close is stale.
for (const modern of [true, false]) {
  const sent = [], received = [];
  let finish;
  const writable = { getWriter: () => ({ write: async message => sent.push(message) }) };
  const readable = { getReader: () => ({ read: () => new Promise(done => { finish = done; }) }) };
  const datagrams = modern ? { readable, incomingMaxBufferedDatagrams: 0, createWritable: () => writable }
    : { readable, writable };
  transport = { ready: Promise.resolve(), closed: new Promise(() => {}), datagrams, close() {} };
  const path = datagramPath(443, 'ff', '00'.repeat(16), data => received.push(data), assert.fail);
  await new Promise(setImmediate);
  assert.equal(datagrams.incomingMaxBufferedDatagrams ?? datagrams.incomingHighWaterMark, DATAGRAM_BACKLOG);
  path.say(1, 2);
  assert.deepEqual([...sent[0].slice(-8)], [0, 0, 0, 1, 0, 0, 0, 2]);
  path.close();
  finish({ value: 1, done: false });
  await new Promise(setImmediate);
  assert.deepEqual(received, []);
}
// Audio may arrive in overlapping bundles after reordering or a burst of loss.
{
  const played = [];
  const hear = Function('sound', section('let heard =', 'function show(piece)') + 'return hear')({
    play: packet => played.push(...packet),
  });
  const send = (...bytes) => hear(Uint8Array.of(0, 8, 0, 0, 0, ...bytes).subarray(1));
  send(0, 0, 1, 10);
  send(1, 0, 1, 11, 0, 1, 12, 0, 1, 13);
  send(0, 0, 1, 10, 0, 1, 11);
  send(4, 0, 2, 14); // truncated
  send(3, 0, 1, 13, 0, 1, 14);
  assert.deepEqual(played, [10, 11, 12, 13, 14]);
}
console.log('Paired repair, audio and fallback passed');
