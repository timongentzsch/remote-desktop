// Drive the page's playback and drag timers without a desktop or a wall clock.
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { runInNewContext } from 'node:vm';

const page = ['shared', 'settings', 'video', 'session', 'input', 'start'].map(name => readFileSync(new URL(`../client/${name}.js`, import.meta.url), 'utf8')).join('\n');
function section(start, end) {
  const from = page.indexOf(start), to = page.indexOf(end, from);
  assert.ok(from >= 0 && to > from);
  return page.slice(from, to);
}

// Only phones cap Auto. Compact must use the existing Auto wire mode, even after rotation.
const device = { settings: { size: {} } };
const videoSize = runInNewContext(section('const PHONE_LIMITS', 'const WINDOW_SETTLE') + 'videoSize', device);
for (const [touch, choice, mode, limit] of [
  [true, 'auto', 'auto', 1920], [true, 'compact', 'auto', 1280], [true, 'host', 'host', 2532],
  [false, 'auto', 'auto', 2532], [false, 'client', 'client', 2532], [false, 'host', 'host', 2532],
]) {
  device.TOUCH = touch;
  device.settings.size.value = choice;
  for (const [width, height, dpr, edge] of [[390, 844, 3, limit], [844, 390, 3, limit], [375, 667, 1.5, 1001]]) {
    device.screen = { width, height };
    device.devicePixelRatio = dpr;
    assert.deepEqual({ ...videoSize() }, { size: mode, display: edge });
  }
}

let timer, delay, shown;
const hand = {
  performance, path: null, udpReady: false,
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
move(8);
timer(); // A moving finger is still waiting for the first picture.
assert.equal(shown.id, 6);
followDrag(7);
assert.equal(shown.id, 7);
key(0, false);
key(0, true);
move(9);
move(10);
timer();
move(11);
timer();
assert.equal(shown.id, 11); // Even the first picture has a bounded wait.
finishDrag();
assert.equal(timer, undefined);

// Press and release while a paint is pending. Each refresh gets one new position.
for (const fps of [15, 30, 60, 120]) {
  let paint, held = false, handsOn = false, time = 0, closed = 0, slow = 0;
  const drawn = [];
  let unpack;
  class VideoDecoder {
    constructor({ output }) { this.output = output; }
    configure() { this.state = 'configured'; }
    reset() { this.state = 'unconfigured'; }
    decode({ timestamp }) { this.output({ timestamp, close() { closed++; } }); }
    close() {}
  }
  const { player, tag, TAG_HEAD } = runInNewContext(
    section('const PADDING =', 'const $ =') + section('// Direct WebGL2 renderer', '// ---- Video over UDP') + `
    const tag = new Uint8Array(TAG_HEAD + VIDEO_HEAD + TAG_TAIL);
    tag[0] = VIDEO; tag[3] = VIDEO_HEAD; tag[TAG_HEAD] = AVC;
    ({ player: videoPlayer(), tag, TAG_HEAD })`, {
      settings: { fps: { value: fps } }, VideoDecoder, EncodedVideoChunk: class { constructor(data) { return data; } },
      performance: { now: () => time }, requestAnimationFrame(resolve) { paint = resolve; }, clearInterval,
      canvas: {}, context: { drawImage(frame) { drawn.push(frame.timestamp / 1000); time += slow; } },
      drag: new Map(), buttonHeld: () => held, handsOn: () => handsOn,
      unpacker(frame) { frame.close(); return new Promise(resolve => { unpack = resolve; }); },
    });
  const tick = async () => {
    time += 1000 / fps;
    paint(time);
    await new Promise(setImmediate);
  };
  player.feed(tag);
  tag[TAG_HEAD + 1] = 1;
  const feed = ms => { tag[5] = ms >> 8; tag[6] = ms; player.feed(tag); };
  feed(1);
  feed(2);
  held = true;
  feed(3);
  await tick();
  assert.deepEqual(drawn, [1, 3]);
  feed(4);
  held = false;
  await tick();
  assert.deepEqual(drawn, [1, 3, 4]);
  // A delayed delivery immediately after a draw is still part of the motion.
  time += 1.5 * 1000 / fps;
  feed(5);
  assert.equal(drawn.length, 3);
  await tick();
  assert.equal(drawn.at(-1), 5);
  // Restoring motion resets the decoder while the idle colour planes are still copying.
  const configure = stacked => {
    tag[TAG_HEAD + 1] = 0;
    tag[TAG_HEAD + 2] = +stacked;
    player.feed(tag);
    tag[TAG_HEAD + 1] = 1;
  };
  configure(true);
  feed(6);
  configure(false);
  feed(7);
  unpack(80);
  await new Promise(setImmediate);
  assert.equal(drawn.at(-1), 7);
  assert.equal(player.measure().decode, 0);
  // A decoder burst spanning several refreshes skips the stale position.
  const step = Math.round(1000 / fps), latest = 8 + 3 * step;
  feed(8);
  feed(latest);
  await tick();
  assert.equal(drawn.at(-1), latest);
  // Consecutive frames at the target cadence still get one paint each.
  feed(latest + step);
  feed(latest + 2 * step);
  await tick();
  assert.equal(drawn.at(-1), latest + step);
  await tick();
  assert.equal(drawn.at(-1), latest + 2 * step);
  // A slow source with room for a refresh can paint directly.
  time += 2 * step - 1;
  feed(latest + 4 * step);
  assert.equal(drawn.at(-1), latest + 4 * step);
  // A link that keeps stalling has pictures held for even motion, until input wants its result at once.
  let at = latest + 4 * step;
  const steady = async () => { feed(at += step); await tick(); };
  const behind = () => at - drawn.at(-1);
  const stall = 100;
  for (let stalls = 0; stalls < 3; stalls++) {
    for (let i = 0; i * step < 500; i++) await steady();
    for (let i = 0; i * step < stall; i++) await tick();
    for (let i = 0; i * step < stall; i++) feed(at += step);
  }
  for (let i = 0; i < 4; i++) await steady();
  const cushioned = behind();
  // A draw that takes over half a refresh does not cost the next one.
  slow = 0.6 * 1000 / fps;
  const before = drawn.length;
  for (let i = 0; i < 5; i++) { feed(at += step); time += 1000 / fps - slow; paint(time); await new Promise(setImmediate); }
  slow = 0;
  if (fps >= 60) assert.ok(drawn.length - before >= 4);
  handsOn = true;
  await steady();
  await steady();
  assert.ok(behind() <= 2 * step, `${behind()} ms behind at ${fps} fps with input`);
  if (fps >= 60) assert.ok(cushioned > 2 * step, `no cushion at ${fps} fps`);
  player.close();
  await tick();
  assert.equal(closed, 12 + (at - latest - 4 * step) / step);
}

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

// With a worklet, sound goes on after the page was suspended, as on a phone that was locked, without old samples.
{
  const heard = [];
  let node = null, plugged = false;
  class Worklet extends AudioContext {
    audioWorklet = { addModule: async () => {} };
    destination = {};
  }
  class AudioWorkletNode {
    constructor() { node = this; }
    port = { postMessage: samples => heard.push(samples) };
    connect() { plugged = true; }
    disconnect() { plugged = false; }
  }
  class Decoder extends AudioDecoder {
    decode() { this.output({ numberOfChannels: 2, numberOfFrames: 4, copyTo() {}, close() {} }); }
  }
  const { sound, speaker } = runInNewContext(section('const CUSHION', '// ---- Pill') + '({ sound: soundPlayer(), speaker })', {
    AbortController, AudioContext: Worklet, AudioWorkletNode, AudioDecoder: Decoder, Blob, Float32Array,
    URL: { createObjectURL: () => '', revokeObjectURL() {} }, EncodedAudioChunk: class {}, window: { AudioDecoder: Decoder },
    SOUND_RATE: 48000, SOUND_CHANNELS: 2, settings: { sound: { value: 'on' } },
  });
  await new Promise(done => setTimeout(done));
  assert.ok(node && plugged);
  for (const state of ['suspended', 'running']) {
    speaker.state = state;
    speaker.dispatchEvent(new Event('statechange'));
  }
  assert.equal(heard.at(-1), null);
  sound.play(new Uint8Array());
  assert.ok(plugged && heard.at(-1)?.length === 2, 'no sound after the page was suspended');
  sound.close();
  assert.ok(!plugged);
}
console.log('Passed video sizing, drag synchronization, bounded fallback, pacing at all frame rates, audio recovery, queue and buffer checks.');
