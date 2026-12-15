// Run against the motion-window fixture on a disposable desktop. See tests/README.md.
import { cadence, percentiles, sleep, withPhone } from './browser.mjs';

const [address, duration = '7'] = process.argv.slice(2);
const seconds = Number(duration);
if (!address || !(seconds >= 1 && seconds <= 120)) throw Error('Expected an address and 1–120 seconds');

const { times, start, released, ...result } = await withPhone(address, async ({ wait, connect, evaluate }) => {
  await connect(`settings.cursor.value = 'no'; settings.sound.value = 'off'; settings.chroma.value = REDUCED;
    ${process.env.TCP === '1' ? 'window.WebTransport = undefined;' : ''}`);
  await wait('connected() && canvas.width > 360');
  await sleep(1800);
  return evaluate(`(${measure.toString()})(${seconds})`);
});
const { gaps, heldPct } = cadence(times, start, released);
result.heldPct = heldPct;
result.gapMs = gaps;
for (const name of ['gapMs', 'moveToRefreshMs', 'driftPx']) result[name] = percentiles(result[name], [.5, .95, 1]);
console.log(JSON.stringify(result));
if (result.updates < 4 || !result.matches || result.changedColour || result.pending || result.dropErrorPx == null) throw Error('Drag did not complete');

// Runs in the browser. Use the tip of the rendered pointer, accounting for the cursor shape's hotspot.
// The host echoes applied moves in video frames. Sample on refresh, excluding unmatched local moves.
async function measure(seconds) {
  const pause = ms => new Promise(resolve => setTimeout(resolve, ms));
  const marker = () => {
    const row = context.getImageData(0, Math.floor(canvas.height * .19), canvas.width, 1).data;
    for (let i = 0; i < row.length; i += 4) {
      if (row[i] > 165 && row[i + 2] > 165 && row[i + 1] < 90) return i / 4 / canvas.width;
    }
    return null;
  };
  if (!pointer.local) throw Error('Requires Local pointer mode');
  key(KEYS.Home, true); key(KEYS.Home, false);
  await pause(500);
  const startX = .18;
  aim = { x: startX, y: .115 };
  zoom = 3;
  place(); touchPosition();
  await pause(520);
  // A delayed Home repaint can leave the previous trial's window at the far edge.
  const resetBy = performance.now() + 3000;
  let last = marker();
  while (last === null || last >= startX) {
    if (performance.now() > resetBy) throw Error('Window did not reset beneath the grab point');
    await pause(50);
    last = marker();
  }
  const offset = startX - last, point = $('point'), sent = new WeakMap();
  const error = x => {
    if (!point.getClientRects().length) throw Error('Local pointer is hidden');
    const box = canvas.getBoundingClientRect();
    // The hotspot offset is in the cursor's own pixels, before zoom and desktop fitting.
    const cursor = point.getBoundingClientRect(), hotX = -parseFloat(getComputedStyle(point).translate) || 0;
    const tip = cursor.left + hotX * cursor.width / point.offsetWidth;
    return Math.abs(tip - box.left - (x + offset) * box.width);
  };
  const times = [], moveToRefreshMs = [], driftPx = [];
  const { left, top, width, height } = pad.getBoundingClientRect();
  const finger = { clientX: left + width / 2, clientY: top + height / 2, pointerId: 1, isPrimary: true, preventDefault() {} };
  let request, start, changedColour = false;
  function observe() {
    changedColour ||= colourDetail !== 'reduced';
    const x = marker();
    // The pointer can advance even when the window did not. Count every visible refresh.
    if (x !== null) driftPx.push(error(x));
    if (x !== null && Math.abs(x - last) > .0008) {
      last = x;
      const now = performance.now();
      times.push(now);
      if (touch && !touch.immediate && sent.has(shownAt)) {
        moveToRefreshMs.push(now - sent.get(shownAt));
        sent.delete(shownAt);
      }
    }
    request = requestAnimationFrame(observe);
  }
  key(BUTTONS[0], true);
  try {
    fingerDown(finger);
    await pause(180);
    start = performance.now();
    observe();
    for (;;) {
      const progress = Math.min(1, (performance.now() - start) / (seconds * 1000));
      const target = startX + .44 * (1 - Math.abs(2 * (progress * 3 % 1) - 1));
      finger.clientX += (target - aim.x) * viewport.w / SPEED;
      fingerMove(finger);
      sent.set(aim, performance.now());
      if (progress === 1) break;
      await new Promise(requestAnimationFrame);
    }
  } finally {
    cancelAnimationFrame(request);
    fingerUp({ ...finger, type: 'pointerup' });
    key(BUTTONS[0], false);
  }
  const updates = times.length, released = performance.now();
  await pause(750);
  const drop = () => {
    const x = marker();
    if (x === null) return [null, null];
    const missed = Math.abs(aim.x - offset - x) * canvas.getBoundingClientRect().width;
    return [+error(x).toFixed(1), +missed.toFixed(1)];
  };
  const [dropErrorPx, targetErrorPx] = drop();
  await pause(2250);
  const [after3sPx, targetAfter3sPx] = drop();
  return { times, start, released, updates, changedColour, matches: moveToRefreshMs.length, visibleHz: +(updates / seconds).toFixed(1),
    moveToRefreshMs, driftPx, dropErrorPx, targetErrorPx, after3sPx, targetAfter3sPx,
    pending: drag.size, picture: $('now-picture').textContent };
}
