// Drive the page's real audio and drag timers without a desktop or a wall clock.
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { runInNewContext } from 'node:vm';

const page = readFileSync(new URL('../index.html', import.meta.url), 'utf8');
function section(start, end) {
  const from = page.indexOf(start), to = page.indexOf(end, from);
  assert.ok(from >= 0 && to > from);
  return page.slice(from, to);
}

let timer, delay, shown;
const hand = {
  TOUCH: true, BUTTONS: [0, 1, 2], touch: {}, positioned: true, moveKind: 0, send() {},
  moves: 0, moveTo() { hand.moves++; }, MASK24: 0xffffff, POINTER_RANGE: 65535,
  aim: {}, shownAt: {},
  clearTimeout() { timer = undefined; },
  setTimeout(f, ms) { timer = f; delay = ms; },
  pan(point) { shown = hand.shownAt = point; },
};
const { key, followDrag, finishDrag, touchPosition, DRAG_WAIT } = runInNewContext(
  section('const held =', 'const releaseAll') + section('const DRAG_LIMIT', 'function fingerMove') +
  '({ key, followDrag, finishDrag, DRAG_WAIT, touchPosition })', hand);
function move(id) {
  hand.aim = { id, x: id / 10, y: .5 };
  touchPosition();
}
key(0, true);
move(1);
timer();
assert.equal(shown.id, 1); // A static desktop may never echo a move.
followDrag(1);
move(2);
move(3);
timer();
assert.equal(shown.id, 1); // Keep a synchronized pointer on the last picture.
followDrag(2);
assert.equal(shown.id, 2);
move(4);
timer();
move(5);
timer();
assert.equal(shown.id, 5); // A moving finger cannot extend the timeout forever.
key(0, false);
key(0, true); // Keep the trackpad finger down across button presses.
move(6);
followDrag(4); // A late echo from the previous drag must not anchor this one.
assert.equal(shown.id, 5);
assert.equal(delay, DRAG_WAIT);
timer();
assert.equal(shown.id, 6);
followDrag(6);
key(0, false);
key(0, true);
move(7);
assert.equal(delay, DRAG_WAIT);
finishDrag();
assert.equal(timer, undefined);

let now = 0, closed = 0, connected;
const starts = [];
class AudioContext extends EventTarget {
  state = 'running';
  get currentTime() { return now; }
  resume() {}
  createGain() {
    return { connect() { connected = this; }, disconnect() { connected = null; } };
  }
  createBuffer() { return { duration: .02 }; }
  createBufferSource() { return { connect(node) { assert.equal(node, connected); }, start(at) { starts.push(at); } }; }
}
class AudioDecoder {
  constructor({ output }) { this.output = output; }
  configure() { this.state = 'configured'; }
  decode() { this.output({ numberOfChannels: 0, close() { closed++; } }); }
  close() { this.state = 'closed'; }
}
const { sound, speaker } = runInNewContext(section('const CUSHION', '// ---- Pill') + '({ sound: soundPlayer(), speaker })', {
  AbortController, AudioContext, AudioDecoder, EncodedAudioChunk: class {}, window: { AudioDecoder },
  SOUND_RATE: 48000, SOUND_CHANNELS: 2, settings: { sound: { value: 'on' } },
});
for (const [arrival, expected] of [[0, .07], [.02, .09], [.12, .13], [.13, .15], [1.5, 1.57]]) {
  now = arrival;
  sound.play(new Uint8Array());
  assert.ok(Math.abs(starts.at(-1) - expected) < 1e-6);
}
for (let i = 0; i < 25; i++) sound.play(new Uint8Array());
assert.ok(starts.at(-1) <= now + .150001);
assert.equal(closed, 30);
const first = connected, queued = starts.length;
speaker.state = 'suspended';
speaker.dispatchEvent(new Event('statechange'));
assert.equal(connected, null);
sound.play(new Uint8Array());
assert.equal(closed, 31);
assert.equal(starts.length, queued);
speaker.state = 'running';
sound.play(new Uint8Array());
assert.ok(connected && connected !== first);
assert.equal(starts.at(-1), now + .07);
sound.close();
assert.equal(connected, null);
console.log('Passed drag synchronization, bounded fallback, audio recovery, queue and buffer checks.');
