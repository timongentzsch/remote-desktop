// Exercise login failures without sending credentials or changing a host's password.
import assert from 'node:assert/strict';
import { withPage } from './browser.mjs';

await withPage(process.argv[2], async ({ evaluate, wait }) => {
  await evaluate(`
    window.attempts = 0;
    window.WebSocket = class {
      static OPEN = 1;
      readyState = 1;
      constructor() {
        attempts++;
        queueMicrotask(() => failure === 'handshake' ? this.close() : this.onopen());
      }
      send(data) {
        if (Array.isArray(JSON.parse(data))) return;
        if (failure === 'refused') this.onmessage({ data: '["refused"]' });
        this.close();
      }
      close() {
        if (this.readyState !== 1) return;
        this.readyState = 3;
        queueMicrotask(() => this.onclose());
      }
    };
    true
  `);
  for (const [failure, expected] of [['handshake', 2], ['interrupted', 1], ['refused', 1]]) {
    await evaluate(`
      window.failure = '${failure}';
      attempts = 0;
      localStorage.password = login.password.value = 'example';
      setConnecting(true);
      connect();
      true
    `);
    await wait("!login.querySelector('.primary').disabled");
    assert.equal(await evaluate('stop'), null, failure);
    assert.equal(await evaluate('attempts'), expected, failure);
    assert.equal(await evaluate('localStorage.password'), failure === 'refused' ? undefined : 'example', failure);
  }
});
