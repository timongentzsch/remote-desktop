// Owner device only. The desktop is observed but never controlled. No screenshot is saved.
import assert from 'node:assert/strict';
import { isIP } from 'node:net';
import { request } from 'node:https';
import { sleep, withPage } from './browser.mjs';

const address = new URL(process.argv[2]);
const mcp = new URL('/mcp', address);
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
      res.on('end', () => resolve(res.statusCode === 200 ? JSON.parse(data).result : res.statusCode));
    });
    req.on('error', reject);
    req.end(body);
  });
}

await withPage(address.href, async ({evaluate}) => {
  const wait = async expression => {
    for (let n = 0; n < 100; n++) {
      if (await evaluate(expression)) return;
      await sleep(100);
    }
    throw Error('Timed out waiting for ' + expression);
  };
  assert.equal(await post('ping'), 403);
  await wait('!agent.hidden && !discovery && !toggle.disabled');
  await evaluate('agent.open = true');
  const name = 'desktop-' + (isIP(address.hostname) ? address.hostname.replaceAll('.', '-') : address.hostname.split('.')[0]);
  for (const [client, expected] of Object.entries({
    claude: 'claude mcp add --scope user --transport http ' + name + ' ' + mcp,
    codex: 'codex mcp add ' + name + ' --url ' + mcp,
    opencode: 'opencode mcp add --global ' + name + ' --url ' + mcp,
    url: mcp.href,
  })) {
    assert.equal(await evaluate(`$('agent-client').value='${client}'; agentSetup(); $('agent-command').textContent`), expected);
  }
  await evaluate("settings.screen.selectedIndex=settings.screen.length-1; showDisplay(); toggle.click(); true");
  await wait("grant && $('agent-note').textContent.includes('Keep this tab')");
  assert.equal(await post('ping', {}, {headers:{Origin:'https://example.org'}}), 403);
  if (process.env.OTHER_PEER) assert.equal(await post('ping', {}, {localAddress: process.env.OTHER_PEER}), 403);
  const initialized = await post('initialize', {protocolVersion:'2025-11-25', capabilities:{},clientInfo:{name:'test',version:'1'}});
  assert.equal(initialized.protocolVersion, '2025-11-25');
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
  if (process.argv[3]) assert.equal(info.text.split(' pixels')[0].replace(' x ','x'), process.argv[3]);
  await evaluate('toggle.click();true');
  await wait('!grant');
  assert.equal(await post('tools/list'), 403);
  console.log('Setup, view-only permissions, screenshot and revocation passed');
});
