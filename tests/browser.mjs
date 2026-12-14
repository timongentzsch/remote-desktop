// Runs a check against its own headless Chrome. CHROME and CHROME_FLAGS select the browser in containers.
import { spawn } from 'node:child_process';
import { on, once } from 'node:events';
import { mkdtempSync, readFileSync } from 'node:fs';
import { rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { setTimeout as sleep } from 'node:timers/promises';

export { sleep };

// The value at a share (0 to 1) of the way through sorted values.
export const percentile = (sorted, share) => sorted[Math.min(sorted.length - 1, Math.floor(share * sorted.length))];

// Sort once per measurement. Keep missed clicks as null when no response arrived.
export function percentiles(values, shares) {
  const sorted = values.filter(Number.isFinite).sort((a, b) => a - b);
  return shares.map(share => sorted.length ? +percentile(sorted, share).toFixed(1) : null);
}

// Include the quiet edges of continuous motion. Count only the portion of each hold beyond 50 ms.
export function cadence(times, start, end) {
  const budget = 50;
  const gaps = [...times, end].map((at, i) => at - (i ? times[i - 1] : start));
  const holds = gaps.filter(ms => ms > budget);
  const excess = holds.reduce((sum, ms) => sum + ms - budget, 0);
  return { gaps, over50: holds.length, heldPct: +(100 * excess / (end - start)).toFixed(2) };
}

// In the page, for delay-check and pointer-check: two places for the remote pointer, the picture's square around
// one, how many of two squares' pixels differ, and moving the pointer to a place.
export const pointerPlaces = `
  const SIDE = 64, pause = ms => new Promise(done => setTimeout(done, ms));
  const places = [[0.25, 0.3], [0.6, 0.65]];
  const patch = ([x, y]) => context.getImageData(Math.round(x * canvas.width) - SIDE / 2, Math.round(y * canvas.height) - SIDE / 2, SIDE, SIDE).data;
  const differing = (a, b) => { let count = 0; for (let i = 0; i < a.length; i += 4) if (Math.abs(a[i] - b[i]) + Math.abs(a[i + 1] - b[i + 1]) + Math.abs(a[i + 2] - b[i + 2]) > 60) count++; return count; };
  const move = ([x, y]) => moveTo(Math.round(x * POINTER_RANGE), Math.round(y * POINTER_RANGE));`;

// Reload so the client sees a touch device when it first chooses the controls.
export function withPhone(address, check) {
  return withPage(address, async page => {
    const { command, evaluate, wait } = page;
    await command('Emulation.setDeviceMetricsOverride', { width: 390, height: 844, deviceScaleFactor: 3, mobile: true });
    await command('Emulation.setTouchEmulationEnabled', { enabled: true, maxTouchPoints: 5 });
    const reload = async () => {
      await evaluate('window.reloading = true');
      await command('Page.reload');
      await wait("!window.reloading && document.readyState === 'complete' && typeof connected === 'function' && TOUCH");
    };
    await reload();
    return check({ ...page, reload });
  });
}

export async function withPage(address, check, evaluateOptions = { awaitPromise: true }) {
  const profile = mkdtempSync(join(tmpdir(), 'desktop-check-'));
  const chrome = spawn(process.env.CHROME ?? '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome', [
    ...(process.env.CHROME_FLAGS?.split(' ') ?? []), '--headless=new', '--remote-debugging-port=0',
    `--user-data-dir=${profile}`, '--ignore-certificate-errors', '--mute-audio',
    '--autoplay-policy=no-user-gesture-required', '--window-size=1280,800', address,
  ], { stdio: 'ignore' });
  const exited = new Promise(done => chrome.once('close', done));
  const stop = () => chrome.kill();
  process.once('SIGINT', stop);
  process.once('SIGTERM', stop);
  let socket;
  try {
    await once(chrome, 'spawn');
    let page;
    for (let tries = 0; !page && tries < 50 && chrome.exitCode === null && !chrome.killed; tries++) {
      await sleep(200);
      try {
        const port = readFileSync(join(profile, 'DevToolsActivePort'), 'utf8').split('\n')[0];
        const targets = await (await fetch(`http://127.0.0.1:${port}/json/list`)).json();
        page = targets.find(target => target.type === 'page' && target.url && target.url !== 'about:blank');
      } catch {} // Chrome is still starting.
    }
    if (!page) throw new Error('Chrome did not open a debugging target');
    socket = new WebSocket(page.webSocketDebuggerUrl);
    await new Promise((resolve, reject) => { socket.onopen = resolve; socket.onerror = reject; });
    const messages = on(socket, 'message', { close: ['close'] });
    let serial = 0;
    // All checks issue one command at a time. Other messages are browser events.
    async function command(method, params) {
      const id = ++serial;
      socket.send(JSON.stringify({ id, method, params }));
      for (;;) {
        const { value, done } = await messages.next();
        if (done) throw new Error(`Chrome disconnected during ${method}`);
        const reply = JSON.parse(value[0].data);
        if (reply.id !== id) continue;
        if (reply.error) throw new Error(reply.error.message);
        return reply.result;
      }
    }
    async function evaluate(expression) {
      const { result, exceptionDetails } = await command('Runtime.evaluate', { expression, returnByValue: true, ...evaluateOptions });
      if (exceptionDetails) throw new Error(exceptionDetails.exception?.description ?? exceptionDetails.text);
      return result.value;
    }
    // DevTools can publish the target URL while its execution context is still about:blank.
    const wait = async condition => {
      const deadline = Date.now() + 15000;
      while (!await evaluate(condition).catch(error => {
        if (/Cannot find default execution context|Execution context was destroyed/.test(error.message)) return false;
        throw error;
      })) {
        if (Date.now() >= deadline) throw Error('Timed out waiting for ' + condition);
        await sleep(100);
      }
    };
    await wait("typeof connected === 'function' && document.readyState === 'complete'");
    // Logs in as the page's Connect button does, without going full screen, with the password in PASSWORD_FILE if
    // that is set; `before` chooses settings first.
    const password = process.env.PASSWORD_FILE && `login.password.value = ${JSON.stringify(readFileSync(process.env.PASSWORD_FILE, 'utf8').trimEnd())};`;
    const connect = (before = '') => evaluate(`${before}; ${password || ''} login.fullscreen.checked = false; login.requestSubmit(); 'submitted'`);
    return await check({ command, evaluate, connect, wait });
  } finally {
    socket?.close();
    stop();
    await exited;
    process.off('SIGINT', stop);
    process.off('SIGTERM', stop);
    // Chromium helpers can finish writing the profile just after the parent exits.
    await rm(profile, { recursive: true, force: true, maxRetries: 5 });
  }
}
