// Records actual received/decoded <canvas> frames during idle -> drag -> scroll over UDP,
// saving both the WebM video and per-rAF telemetry JSON for micro-stutter analysis.
// Env: KBPS (default 10000), UDP (default 1), CHROMA (default auto), OUT_WEBM, OUT_JSON,
//      IDLE_MS (default 5000), DRAG_MS (default 6000), SCROLL_MS (default 5000).
import { writeFileSync } from 'node:fs';
import { cadence, percentiles, sleep, withPage } from './browser.mjs';

const [address = 'https://rd-rate-host:8765/'] = process.argv.slice(2);
const kbps = process.env.KBPS ?? '8000';
const udp = (process.env.UDP ?? '1') !== '0';
const chroma = process.env.CHROMA ?? 'auto';
const wheelStep = Number(process.env.WHEEL_STEP ?? 120);
const idleMs = Number(process.env.IDLE_MS ?? 5500);
const dragMs = Number(process.env.DRAG_MS ?? 6000);
const scrollMs = Number(process.env.SCROLL_MS ?? 5000);
const outWebm = process.env.OUT_WEBM ?? '/tmp/stutter.webm';
const outJson = process.env.OUT_JSON ?? '/tmp/stutter.json';

const result = await withPage(address, async ({ connect, evaluate, wait }) => {
  await connect(`${udp ? '' : 'window.WebTransport = undefined;'}
    settings.bitrate.value = ${JSON.stringify(kbps)};
    if (!settings.bitrate.value) settings.bitrate.value = '8000';
    settings.size.value = ${JSON.stringify(process.env.SIZE ?? 'host')};
    settings.chroma.value = ${JSON.stringify(chroma)};
    settings.cursor.value = 'local';
    settings.fps.value = '60';
    settings.sound.value = 'off';`);
  await wait('connected() && canvas.width > 360');
  await sleep(idleMs);
  return evaluate(`(${record.toString()})(${dragMs}, ${scrollMs}, ${wheelStep})`);
});

if (result.webmBase64) {
  writeFileSync(outWebm, Buffer.from(result.webmBase64, 'base64'));
} else {
  console.error('WARNING: MediaRecorder produced empty video buffer:', result.recorderError ?? 'unknown');
}

const stats = {};
for (const phase of ['drag', 'scroll']) {
  const rows = result.samples.filter(s => s.phase === phase);
  const start = rows[0]?.t ?? 0;
  const end = rows[rows.length - 1]?.t ?? start + 1;
  const changes = [];
  const drawTimes = [];
  let prevPos = null, prevDraws = -1;
  for (const r of rows) {
    if (r.draws !== prevDraws) {
      if (prevDraws >= 0) drawTimes.push(r.t);
      prevDraws = r.draws;
    }
    if (r.pos !== null && r.pos !== prevPos) {
      if (prevPos !== null) changes.push(r.t);
      prevPos = r.pos;
    }
  }
  const c = cadence(changes, start, end);
  const [p50, p95, p99, worst] = percentiles(c.gaps, [0.5, 0.95, 0.99, 1]);
  const dc = cadence(drawTimes, start, end);
  const [dp50, dp95, dp99, dworst] = percentiles(dc.gaps, [0.5, 0.95, 0.99, 1]);
  const sizeChanges = [];
  let prevSize = null;
  for (const r of rows) {
    const sz = `${r.width}x${r.height}`;
    if (prevSize && sz !== prevSize) sizeChanges.push({ t: +(r.t - start).toFixed(1), from: prevSize, to: sz });
    prevSize = sz;
  }
  const freezesOver33 = c.gaps.filter(g => g > 33.4).length;
  const freezesOver50 = c.over50;
  const duplicateRafs = rows.filter((r, i) => i > 0 && r.pos === rows[i - 1].pos && r.pos !== null).length;
  stats[phase] = {
    elapsedMs: +(end - start).toFixed(1),
    rafCount: rows.length,
    draws: (rows[rows.length - 1]?.draws ?? 0) - (rows[0]?.draws ?? 0),
    posUpdates: changes.length,
    duplicateRafs,
    p50, p95, p99, worst,
    drawP50: dp50, drawP95: dp95, drawP99: dp99, drawWorst: dworst,
    freezesOver33, freezesOver50,
    heldPct: c.heldPct,
    sizeChanges,
    startPicture: rows[0]?.picture ?? '',
    endPicture: rows[rows.length - 1]?.picture ?? '',
    startRate: rows[0]?.rate ?? '',
    endRate: rows[rows.length - 1]?.rate ?? '',
  };
}

const payload = {
  mimeType: result.mimeType,
  webmBytes: result.webmBytes,
  recorderError: result.recorderError ?? null,
  idlePicture: result.idlePicture,
  idleSize: result.idleSize,
  idleRate: result.idleRate,
  stats,
  samples: result.samples,
};
writeFileSync(outJson, JSON.stringify(payload, null, 2));
console.log(JSON.stringify({
  webmBytes: result.webmBytes,
  mimeType: result.mimeType,
  idlePicture: result.idlePicture,
  idleSize: result.idleSize,
  idleRate: result.idleRate,
  stats,
}, null, 2));
if (result.webmBytes <= 0) throw Error('Recorded WebM is empty');
if (stats.drag.posUpdates < 10 || stats.scroll.posUpdates < 10) {
  throw Error(`Too few motion updates: drag=${stats.drag.posUpdates}, scroll=${stats.scroll.posUpdates}`);
}

async function record(dragMs, scrollMs, wheelStep) {
  const wait = ms => new Promise(done => setTimeout(done, ms));
  const move = (x, y) => moveTo(Math.round(x * POINTER_RANGE), Math.round(y * POINTER_RANGE));
  const reset = async () => { key(KEYS.Home, true); key(KEYS.Home, false); await wait(450); };
  const samplePos = kind => {
    const w = canvas.width, h = canvas.height;
    if (!w || !h) return null;
    const y = kind === 'scroll' ? Math.floor(h * 0.51) : Math.floor(h * 0.19);
    const pixels = context.getImageData(0, y, w, 1).data;
    for (let x = 0; x < w; x++) {
      const i = x * 4, r = pixels[i], g = pixels[i + 1], b = pixels[i + 2];
      if (kind === 'scroll' ? g > 165 && r < 85 && b < 90 : r > 165 && b > 165 && g < 85)
        return Math.round(x / w * 10000) / 10;
    }
    return null;
  };

  const idlePicture = $('now-picture').textContent;
  const idleSize = `${canvas.width}x${canvas.height}`;
  const idleRate = $('now-bitrate').textContent;

  const samples = [];
  let phase = 'prep', draws = 0, rafId = 0, active = true;
  const origDraw = context.drawImage;
  context.drawImage = function(...args) { draws++; return origDraw.apply(this, args); };

  const mimeCandidates = ['video/webm;codecs=vp9', 'video/webm;codecs=vp8', 'video/webm'];
  const mimeType = typeof MediaRecorder !== 'undefined'
    ? (mimeCandidates.find(m => MediaRecorder.isTypeSupported(m)) ?? '')
    : '';
  let recorder = null, chunks = [], recorderError = null;
  const stream = typeof canvas.captureStream === 'function' ? canvas.captureStream(60) : null;
  if (stream && mimeType) {
    try {
      recorder = new MediaRecorder(stream, { mimeType, videoBitsPerSecond: 12_000_000 });
      recorder.ondataavailable = ev => { if (ev.data && ev.data.size > 0) chunks.push(ev.data); };
      recorder.onerror = ev => { recorderError = String(ev.error ?? ev); };
      recorder.start(250);
    } catch (e) {
      recorderError = String(e);
    }
  } else {
    recorderError = !stream ? 'captureStream unavailable' : 'MediaRecorder mimeType unavailable';
  }

  const t0 = performance.now();
  const rowHash = () => {
    const w = canvas.width, h = canvas.height;
    if (!w || !h) return 0;
    const p = context.getImageData(0, Math.floor(h * 0.2), w, 1).data;
    let hash = 2166136261;
    for (let i = 0; i < p.length; i += 16) hash = Math.imul(hash ^ p[i], 16777619);
    return hash >>> 0;
  };
  let lastHash = 0, visualDraws = 0;
  const observe = () => {
    if (!active) return;
    if (phase === 'drag' || phase === 'scroll') {
      const h = rowHash();
      if (h !== lastHash && lastHash !== 0) visualDraws++;
      lastHash = h;
      samples.push({
        t: +(performance.now() - t0).toFixed(2),
        phase,
        draws: Math.max(draws, visualDraws),
        pos: samplePos(phase),
        width: canvas.width,
        height: canvas.height,
        picture: $('now-picture').textContent,
        rate: $('now-bitrate').textContent,
      });
    }
    rafId = requestAnimationFrame(observe);
  };
  rafId = requestAnimationFrame(observe);

  async function runDrag() {
    await reset();
    move(0.18, 0.115);
    await wait(300);
    phase = 'drag';
    key(BUTTONS[0], true);
    const start = performance.now(), end = start + dragMs;
    try {
      for (let due = start; performance.now() < end; due += 1000 / 60) {
        const cycle = ((performance.now() - start) % 1600) / 1600;
        move(0.18 + 0.51 * (1 - Math.abs(2 * cycle - 1)), 0.115);
        if (due < performance.now() - 20) due = performance.now();
        await wait(Math.max(0, due + 1000 / 60 - performance.now()));
      }
    } finally {
      key(BUTTONS[0], false);
    }
    phase = 'gap';
    await wait(300);
  }

  async function runScroll() {
    await reset();
    move(0.8, 0.75);
    await wait(250);
    phase = 'scroll';
    const start = performance.now(), end = start + scrollMs;
    for (let due = start; performance.now() < end; due += 1000 / 60) {
      send('scroll', 0, -wheelStep);
      if (due < performance.now() - 20) due = performance.now();
      await wait(Math.max(0, due + 1000 / 60 - performance.now()));
    }
    phase = 'done';
    await wait(200);
  }

  try {
    move(0.8, 0.75);
    await wait(150);
    key(BUTTONS[0], true); key(BUTTONS[0], false);
    await wait(150);
    await runDrag();
    await runScroll();
  } finally {
    active = false;
    cancelAnimationFrame(rafId);
    context.drawImage = origDraw;
  }

  let webmBase64 = '', webmBytes = 0;
  if (recorder && recorder.state !== 'inactive') {
    await new Promise(resolve => { recorder.onstop = resolve; recorder.stop(); });
    stream.getTracks().forEach(t => t.stop());
    const blob = new Blob(chunks, { type: mimeType || 'video/webm' });
    webmBytes = blob.size;
    if (webmBytes > 0) {
      const buf = new Uint8Array(await blob.arrayBuffer());
      let bin = '';
      for (let i = 0; i < buf.length; i += 0x8000) {
        bin += String.fromCharCode(...buf.subarray(i, i + 0x8000));
      }
      webmBase64 = btoa(bin);
    }
  }

  return {
    mimeType,
    webmBytes,
    webmBase64,
    recorderError,
    idlePicture,
    idleSize,
    idleRate,
    samples,
  };
}
