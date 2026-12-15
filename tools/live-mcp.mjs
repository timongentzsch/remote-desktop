#!/usr/bin/env node
// Optional stdio transport for agents. Only watch opens video. The host still
// authorizes every call, captures decision images and owns input coordinates.
import { spawn } from 'node:child_process';
import { createInterface } from 'node:readline';
import { pipeline } from 'node:stream/promises';

const endpoint = new URL(process.argv[2]);
if (
  endpoint.protocol !== 'https:' ||
  endpoint.pathname !== '/mcp' ||
  endpoint.username ||
  endpoint.password ||
  endpoint.search ||
  endpoint.hash
)
  throw Error('Use the HTTPS MCP URL from the connect screen.');

const WIDTH = 128,
  HEIGHT = 72,
  SAMPLES = WIDTH * HEIGHT;
const DELTA = 24,
  MIN_CHANGED = Math.ceil(SAMPLES / 100);
const MAX_WAIT = 5000,
  DEFAULT_WAIT = 1000,
  IDLE = 30000;
const tool = {
  name: 'watch',
  annotations: { readOnlyHint: true },
  description:
    'Watch for broad scene changes. First call starts local video analysis and returns a full screenshot. Later calls return a fresh screenshot on change or text on timeout. Small updates may be missed. Use screenshot for details.',
  inputSchema: {
    type: 'object',
    additionalProperties: false,
    properties: { ms: { type: 'integer', minimum: 1, maximum: MAX_WAIT, default: DEFAULT_WAIT } },
  },
};

async function post(url, value, signal = AbortSignal.timeout(30000)) {
  const response = await fetch(url, {
    method: 'POST',
    redirect: 'error',
    signal,
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(value),
  });
  if (!response.ok) {
    await response.body?.cancel();
    throw Error('Desktop HTTP ' + response.status + '. Check the grant and live video setting.');
  }
  return response;
}

// Ignore small pointer and caret changes. Compare with the last observation
// rather than adjacent frames so gradual transitions accumulate.
function changed(frame, reference) {
  if (!reference) return true;
  let n = 0;
  for (let i = 0; i < SAMPLES; i++) {
    if (Math.abs(frame[i] - reference[i]) >= DELTA && ++n >= MIN_CHANGED) return true;
  }
  return false;
}

let feed, idle;
function stop() {
  clearTimeout(idle);
  feed?.abort.abort();
  feed = undefined;
}

// Read a low-resolution luma plane per frame. FFmpeg reads only the pipe.
// Retain the reference and latest thumbnails and a single partial frame.
async function openFeed() {
  const abort = new AbortController();
  const opening = setTimeout(() => abort.abort(), MAX_WAIT);
  const response = await post(new URL('/mcp/live', endpoint), {}, abort.signal).finally(() => clearTimeout(opening));
  const decoder = spawn('ffmpeg', [
    '-nostdin', '-loglevel', 'error', '-protocol_whitelist', 'pipe', '-threads', '1',
    '-probesize', '32', '-analyzeduration', '1', '-fpsprobesize', '0', '-flags', 'low_delay',
    '-f', 'flv', '-i', 'pipe:0', '-filter_threads', '1', '-vf', `scale=${WIDTH}:${HEIGHT}:flags=area`,
    '-fps_mode', 'passthrough', '-pix_fmt', 'gray', '-f', 'rawvideo', 'pipe:1',
  ], { stdio: ['pipe', 'pipe', 'inherit'] });
  const state = (feed = { abort });
  const end = () => {
    if (state === feed) stop();
    state.wake?.();
  };
  abort.signal.addEventListener('abort', () => decoder.kill(), { once: true });
  decoder.once('error', end).once('close', end);
  pipeline(response.body, decoder.stdin).then(end, end);
  let frame = Buffer.alloc(SAMPLES),
    used = 0;
  decoder.stdout.on('data', (chunk) => {
    for (let offset = 0; offset < chunk.length;) {
      const bytes = chunk.copy(frame, used, offset);
      used += bytes;
      offset += bytes;
      if (used === SAMPLES) {
        state.latest = frame;
        frame = Buffer.alloc(SAMPLES);
        used = 0;
        if (state.wake && changed(state.latest, state.reference)) state.wake();
      }
    }
  });
}

async function observe(ms) {
  clearTimeout(idle);
  if (!feed) await openFeed();
  const state = feed;
  if (!state) throw Error('Live video stopped.');
  if (!state.latest || !changed(state.latest, state.reference)) {
    await new Promise((resolve) => {
      const timer = setTimeout(resolve, state.reference ? ms : MAX_WAIT);
      state.wake = () => {
        clearTimeout(timer);
        resolve();
      };
    });
    state.wake = undefined;
  }
  if (feed !== state || !state.latest)
    throw Error('Live video unavailable. Check FFmpeg, the selected screen and the grant.');
  idle = setTimeout(stop, IDLE);
  return state;
}

let allowed = false;
async function respond(query) {
  const { method, params, id } = query;
  const watch = method === 'tools/call' && params?.name === tool.name;
  let state;
  if (watch) {
    if (!allowed) throw Error('Enable live video and reconnect before using watch.');
    const args = params.arguments ?? {};
    if (
      typeof args !== 'object' ||
      Array.isArray(args) ||
      Object.keys(args).some((k) => k !== 'ms') ||
      ('ms' in args && (!Number.isInteger(args.ms) || args.ms < 1 || args.ms > MAX_WAIT))
    )
      throw Error('Invalid watch arguments.');
    state = await observe(args.ms ?? DEFAULT_WAIT);
    if (!changed(state.latest, state.reference)) {
      await (await post(endpoint, { jsonrpc: '2.0', id, method: 'ping' })).json();
      return { jsonrpc: '2.0', id, result: { content: [{ type: 'text', text: 'No large visual change.' }] } };
    }
    query = { ...query, params: { name: 'screenshot', arguments: {} } };
  }
  const reference = state?.latest;
  const response = await post(endpoint, query);
  if (response.status === 202) return;
  const reply = await response.json();
  if (method === 'initialize') {
    stop();
    allowed = reply.result?.capabilities?.experimental?.desktopVideo?.path === '/mcp/live';
  }
  if (method === 'tools/list' && allowed) reply.result?.tools.push(tool);
  if (state && reply.result?.content?.some((c) => c.type === 'image')) state.reference = reference;
  return reply;
}

try {
  for await (const line of createInterface({ input: process.stdin })) {
    let query;
    try {
      query = JSON.parse(line);
      const reply = await respond(query);
      if (reply) console.log(JSON.stringify(reply));
    } catch (error) {
      stop();
      if (query?.id !== undefined)
        console.log(JSON.stringify({ jsonrpc: '2.0', id: query.id, error: { code: -32000, message: error.message } }));
    }
  }
} finally {
  stop();
}
