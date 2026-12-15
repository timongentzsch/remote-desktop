// Default is view only. Use --control only with a disposable desktop. No screenshot is saved.
import assert from 'node:assert/strict';
import { isIP } from 'node:net';
import { request } from 'node:https';
import { sleep, withPage } from './browser.mjs';

const address = new URL(process.argv[2]);
const mcp = new URL('/mcp', address);
function video(options = {}) {
  return new Promise((resolve, reject) => {
    const req = request(new URL('/mcp/live', address), {
      method: 'POST', rejectUnauthorized: !process.env.TEST_CERT,
      headers: {'Content-Type':'application/json', 'Content-Length':2}, ...options,
    }, resolve);
    req.on('error', reject);
    req.end('{}');
  });
}

function post(method, params = {}, options = {}) {
  const id = method.startsWith('notifications/') ? undefined : 1;
  const body = JSON.stringify({ jsonrpc: '2.0', id, method, params });
  return new Promise((resolve, reject) => {
    const req = request(mcp, {
      method: 'POST', rejectUnauthorized: !process.env.TEST_CERT,
      headers: { 'Content-Type': 'application/json', 'Content-Length': Buffer.byteLength(body) }, ...options,
    }, res => {
      let data = '';
      res.on('data', chunk => data += chunk);
      res.on('end', () => {
        if (res.statusCode !== 200) return resolve(res.statusCode);
        const reply = JSON.parse(data);
        resolve(reply.error ?? reply.result);
      });
    });
    req.on('error', reject);
    req.end(body);
  });
}

await withPage(address.href, async ({ evaluate, wait }) => {
  assert.equal(await post('ping'), 403);
  await wait('!agent.hidden && !discovery && !toggle.disabled');
  await evaluate('agent.open = true');
  const name = 'desktop-' + (isIP(address.hostname) ? address.hostname.replaceAll('.', '-') : address.hostname.split('.')[0]);
  for (const [client, expected] of Object.entries({
    claude: 'claude mcp add --scope user --transport http ' + name + ' ' + mcp,
    codex: 'codex mcp add ' + name + ' --url ' + mcp,
    opencode: 'opencode mcp add ' + name + ' --global --url ' + mcp,
    url: mcp.href,
  })) {
    assert.equal(await evaluate(`$('agent-client').value='${client}'; agentSetup(); $('agent-command').textContent`), expected);
  }
  await evaluate("settings.screen.selectedIndex=settings.screen.length-1; showDisplay(); toggle.click(); true");
  await wait("grant && $('agent-note').textContent.includes('Keep this tab')");
  assert.equal(await post('ping', {}, {headers:{Origin:'https://example.org'}}), 403);
  if (process.env.OTHER_PEER) assert.equal(await post('ping', {}, {localAddress: process.env.OTHER_PEER}), 403);
  assert.equal((await post('server/discover')).code, -32601);
  const initialized = await post('initialize', {protocolVersion:'2025-11-25', capabilities:{},clientInfo:{name:'test',version:'1'}});
  assert.equal(initialized.protocolVersion, '2025-11-25');
  assert(!initialized.capabilities.experimental);
  assert.equal((await video()).statusCode, 403);
  assert.equal(await post('notifications/initialized'), 202);
  assert.deepEqual((await post('tools/list')).tools.map(t => t.name), ['screenshot']);
  const denied = await post('tools/call', {name:'click',arguments:{}});
  assert(denied.isError && denied.content[0].text.includes('View-only'));
  const shot = await post('tools/call', {name:'screenshot',arguments:{}});
  if (shot.isError) throw Error(shot.content[0].text);
  const [info, image] = shot.content;
  assert.equal(image.mimeType, 'image/jpeg');
  assert.equal(Buffer.from(image.data,'base64').readUInt16BE(), 0xffd8);
  console.log(info.text);
  if (process.argv[3] && process.argv[3] !== '--control') assert.equal(info.text.split(' pixels')[0].replace(' x ','x'), process.argv[3]);
  await evaluate('toggle.click();true');
  await wait('!grant');
  assert.equal(await post('tools/list'), 403);
  console.log('Setup, view-only permissions, screenshot and revocation passed');
  if (!process.argv.includes('--control')) return;
  await evaluate("mode.value='control'; liveVideo.checked=true; toggle.click(); true");
  await wait("grant && $('agent-note').textContent.includes('Keep this tab')");
  assert(await evaluate("liveVideo.disabled && agentTitle.textContent.includes('Video allowed')"));
  const live = (await post('initialize')).capabilities.experimental.desktopVideo;
  assert.equal(live.path, '/mcp/live');
  assert.equal((await video({headers:{Origin:'https://example.org'}})).statusCode, 403);
  if (process.env.OTHER_PEER) assert.equal((await video({localAddress:process.env.OTHER_PEER})).statusCode, 403);
  const feed = await video();
  assert.equal(feed.statusCode, 200);
  assert.equal(feed.headers['content-type'], live.mimeType);
  let header = Buffer.alloc(0), bytes = 0;
  const closed = new Promise(resolve => feed.once('close',resolve));
  feed.on('data', chunk => {
    bytes += chunk.length;
    if (header.length < 3) header = Buffer.concat([header,chunk.subarray(0,3)]);
  });
  assert.equal((await video()).statusCode, 409);
  const call = (name, args = {}) => post('tools/call', {name, arguments:args});
  const batch = actions => call('sequence', {actions});
  const move = {type:'move', x:23, y:35};
  const tools = (await post('tools/list')).tools;
  const schema = tools.find(t => t.name === 'sequence').inputSchema.properties.actions;
  assert.deepEqual(schema.items.oneOf.map(s => s.properties.type.const), tools.slice(1,-1).map(t => t.name));
  assert.match((await batch([move])).content[0].text, /screenshot before/);
  const initial = await call('screenshot');
  assert(!initial.isError);
  assert.equal(header.subarray(0,3).toString(), 'FLV');
  const before = bytes;
  const after = initial.content[2].text.split(' ')[1];
  assert.match(after, /^[0-9a-f]{16}$/);
  assert((await call('screenshot',{after:'invalid'})).isError);
  const bad = await batch([move, {type:'press', keys:'bad-key'}]);
  assert(bad.isError && bad.content[0].text.includes('No input sent'));
  const result = await batch([move,{type:'wait',ms:80}]);
  assert(!result.isError);
  assert.match(result.content[0].text, /2 steps completed/);
  assert.equal(result.content[1].text, initial.content[0].text);
  assert.equal(result.content[2].mimeType, 'image/jpeg');
  assert.equal(result.content.filter(c => c.type === 'image').length, 1);
  assert(bytes > before && !feed.destroyed);
  assert((await call('screenshot',{after})).content.some(c => c.type === 'image'));
  const pending = batch([{type:'wait',ms:1000},move]);
  await sleep(120);
  assert.match((await call('screenshot')).content[0].text, /Another tool/);
  await evaluate('toggle.click();true');
  await wait('!grant');
  const stopped = await pending;
  assert(stopped.isError && stopped.content[0].text.includes('MCP access stopped'));
  await Promise.race([closed,sleep(2000)]);
  assert(feed.destroyed && await evaluate('!liveVideo.checked'));
  assert.equal((await video()).statusCode, 403);
  assert.equal(await post('ping'), 403);
  console.log('Control, full validation, serialized input, one final image and interruption passed');
});
