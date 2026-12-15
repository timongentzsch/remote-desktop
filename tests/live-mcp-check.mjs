// Run against an isolated desktop that changes colour on downward scroll.
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { createInterface } from 'node:readline';
import { readFile } from 'node:fs/promises';
import { fileURLToPath } from 'node:url';
import { withPage, sleep } from './browser.mjs';

const endpoint = new URL('/mcp', process.argv[2]);
await withPage(endpoint.origin, async ({ evaluate, wait }) => {
  await wait('!agent.hidden && !discovery && !toggle.disabled');
  const adapter = new URL('../tools/live-mcp.mjs', import.meta.url);
  const downloaded = await fetch(new URL('/live-mcp.mjs', endpoint));
  assert.equal(downloaded.headers.get('content-type'), 'application/octet-stream');
  assert.equal(await downloaded.text(), await readFile(adapter, 'utf8'));
  const client = spawn(process.execPath, [fileURLToPath(adapter), endpoint.href], {
    stdio: ['pipe', 'pipe', 'inherit'],
  });
  const replies = createInterface({ input: client.stdout })[Symbol.asyncIterator]();
  let id = 0;
  async function send(method, params) {
    client.stdin.write(JSON.stringify({ jsonrpc: '2.0', method, params, id: ++id }) + '\n');
    const reply = JSON.parse((await replies.next()).value);
    assert.equal(reply.id, id);
    return reply;
  }
  async function call(name, args = {}) {
    const response = await send('tools/call', { name, arguments: args });
    assert(!response.error, response.error?.message);
    assert(!response.result.isError, response.result.content[0].text);
    return response.result.content;
  }
  const grant = async (live) => {
    await evaluate(`agent.open=true;mode.value='control';liveVideo.checked=${live};toggle.click();true`);
    await wait("grant && $('agent-note').textContent.includes('Keep this tab')");
    assert((await send('initialize', { protocolVersion: '2025-11-25' })).result);
    const names = (await send('tools/list')).result.tools.map((t) => t.name);
    assert.equal(names.includes('watch'), live);
  };
  const stop = async () => {
    await evaluate('toggle.click();true');
    await wait('!grant');
  };
  try {
    await grant(false);
    assert((await send('tools/call', { name: 'watch', arguments: {} })).error);
    await stop();
    await grant(true);
    const start = performance.now();
    const base = await call('watch');
    assert.equal(base[1].mimeType, 'image/jpeg');
    console.log('First observation ms', Math.round(performance.now() - start));
    const region = { x: 25, y: 85, width: 119, height: 40 };
    const crop = await call('screenshot', { region });
    assert.match(crop[0].text, /detail/);
    console.log(crop[0].text);
    const result = await call('sequence', {
      actions: [
        { type: 'press', keys: 'Shift', ms: 150 },
        { type: 'click', button: 'triple', x: 400, y: 150, modifiers: 'Shift' },
        {
          type: 'drag',
          x: 220,
          y: 80,
          to_x: 670,
          to_y: 310,
          via: [
            { x: 220, y: 310 },
            { x: 350, y: 200 },
          ],
          modifiers: 'Ctrl',
        },
      ],
    });
    assert.equal(result.filter((x) => x.type === 'image').length, 1);
    const idle = await call('watch', { ms: 350 });
    assert.equal(idle[0].text, 'No large visual change.');
    assert.equal(idle.length, 1);
    console.log('PASS pointer-only movement suppressed');
    const began = performance.now();
    await call('scroll', { x: 603, y: 665, dx: 0, dy: 120, modifiers: 'Shift' });
    const fresh = await call('watch', { ms: 2500 });
    assert.equal(fresh[1]?.mimeType, 'image/jpeg');
    assert.notEqual(fresh[2].text, base[2].text);
    console.log('PASS scene change including async response ms', Math.round(performance.now() - began));
    const hold = send('tools/call', { name: 'press', arguments: { keys: 'Ctrl+Shift', ms: 1000 } });
    await sleep(180);
    await stop();
    assert((await hold).result.isError);
    assert((await send('tools/call', { name: 'watch', arguments: { ms: 10 } })).error);
    console.log('PASS revoked hold and feed');
  } finally {
    client.stdin.end();
    client.kill();
  }
});
