// Run against the motion-window fixture on a disposable desktop. See tests/README.md.
import { cadence, percentile, sleep, withPhone } from './browser.mjs';

const [address, duration = '7'] = process.argv.slice(2);
const seconds = Number(duration);
if (!address || !(seconds >= 1 && seconds <= 120)) throw Error('Expected an address and 1–120 seconds');

const { times, start, released, ...result } = await withPhone(address, async ({ wait, connect, evaluate }) => {
  await connect(`settings.cursor.value = 'no'; settings.sound.value = 'off'; settings.chroma.value = REDUCED;
    settings.size.value = 'host'; ${process.env.TCP === '1' ? 'window.WebTransport = undefined;' : ''}`);
  await wait('connected() && canvas.width > 360');
  await sleep(1800);
  return evaluate(`(${measure.toString()})(${seconds})`);
});
const { gaps, heldPct } = cadence(times, start, released);
result.gapMs = gaps;
result.heldPct = heldPct;
for (const name of ['gapMs', 'moveToRefreshMs', 'driftPx']) {
  const sorted = result[name].sort((a, b) => a - b);
  result[name] = [.5, .95, 1].map(q => sorted.length ? +percentile(sorted, q).toFixed(1) : null);
}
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
    const tip = point.getBoundingClientRect().left - (parseFloat(getComputedStyle(point).translate) || 0);
    return Math.abs(tip - box.left - (x + offset) * box.width);
  };
  const times = [], moveToRefreshMs = [], driftPx = [];
  const finger = { clientX: 110, clientY: 645, pointerId: 3, isPrimary: true, preventDefault() {} };
  let request, start, changedColour = false;
  function observe() {
    changedColour ||= colourDetail !== 'reduced';
    const x = marker();
    if (x !== null && Math.abs(x - last) > .0008) {
      last = x;
      const now = performance.now();
      times.push(now);
      driftPx.push(error(x));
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
