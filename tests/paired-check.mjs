// Exercise the real Rust packetizer and the page's joiner together. No server or browser required.
import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { mkdtempSync, readFileSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

const page = readFileSync(new URL('../index.html', import.meta.url), 'utf8');
const section = (a, b) => page.slice(page.indexOf(a), page.indexOf(b, page.indexOf(a)));
let transport;
const browser = { WebTransport: class { constructor() { return transport; } } };
const { pieceJoiner, PAIRED, datagramPath, DATAGRAM_BACKLOG } = Function('window', 'location', 'WebTransport',
  section('const PADDING =', 'const AVC =') + section('const PAIRED =', '// ---- Sound')
  + '\nreturn { pieceJoiner, PAIRED, datagramPath, DATAGRAM_BACKLOG }')(browser, { hostname: 'test' }, browser.WebTransport);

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
                let mut packets = fec::cut(n as u32, &data, fec::HEAD + 40, 0.02, 0.);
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
feed([...A, config[0], ...B]);  // first frame overtook the configuration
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
// A delayed original can still complete the sequence after we have reported a gap.
const late = [];
let asked = 0;
const waiting = pieceJoiner(bytes => late.push([...bytes]), () => asked++);
for (const p of [config[0], ...B]) waiting.take(Uint8Array.from(p));
await new Promise(resolve => setTimeout(resolve, 30));
assert.equal(asked, 1);
for (const p of [...A, ...A]) waiting.take(Uint8Array.from(p));
assert.deepEqual(late, fixturesById.slice(0, 3).map(([data]) => data));
waiting.close();
// Losing the configuration on a new UDP path should cost one reorder window, not a host timeout.
for (const first of [0, 1]) {
  let requests = 0;
  const shown = [];
  const joining = pieceJoiner(bytes => shown.push([...bytes]), () => requests++);
  joining.take(Uint8Array.from(config[0]));
  joining.restart(first);
  for (const packet of B) joining.take(Uint8Array.from(packet));
  await new Promise(resolve => setTimeout(resolve, 30));
  assert.equal(requests, 1);
  assert.equal(joining.status()[1], first);
  assert.equal(shown.length, 1);
  const header = Uint8Array.from(config[0]);
  new DataView(header.buffer).setUint32(1, 1);
  joining.take(header);
  assert.deepEqual(shown.slice(1), [fixturesById[0][0], fixturesById[2][0]]);
  joining.close();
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
// Two incomplete neighbours cannot unlock each other. The usual recovery request must still fire.
await new Promise((resolve, reject) => {
  const timeout = setTimeout(() => reject(Error('Missing gap report')), 1000);
  const stalled = pieceJoiner(() => {}, () => {
    clearTimeout(timeout);
    assert.deepEqual(stalled.status(), [0, 1]);
    stalled.close();
    resolve();
  });
  for (const p of [config[0], ...A.slice(1), shared(b), ...B.slice(1)]) stalled.take(Uint8Array.from(p));
});
console.log('Paired repair and fallback passed');
