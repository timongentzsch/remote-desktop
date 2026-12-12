// Run against a disposable host with at least two screens. Pass the second screen's expected pixels.
import assert from 'node:assert/strict';
import { sleep, withPage } from './browser.mjs';

const [address, expected] = process.argv.slice(2);
await withPage(address, async ({ connect, evaluate }) => {
  const until = async condition => {
    for (let n = 0; n < 100; n++) {
      if (await evaluate(condition)) return;
      await sleep(100);
    }
    throw Error('Timed out waiting for ' + condition);
  };
  await until('!discovery && settings.screen.length >= 2');
  assert.equal(await evaluate('connected() || !!socket'), false);
  assert.match(await evaluate("$('display-info').textContent"), /People at the host/);
  const names = await evaluate('[...settings.screen.options].map(option => option.value)');
  await connect("settings.size.value = 'host'; settings.screen.selectedIndex = 1; settings.sound.value = 'off'");
  await until("connected() && canvas.width > 300");
  assert.equal(await evaluate('settings.screen.value'), names[1]);
  if (expected) assert.equal(await evaluate("canvas.width + 'x' + canvas.height"), expected);
  await evaluate("settings.screen.add(new Option('missing-test-screen', 'missing-test-screen', false, true)); connect(); true");
  await until("missingScreen && connected() && settings.screen.selectedIndex === 0");
  assert.equal(await evaluate('settings.screen.value'), names[0]);
  assert.match(await evaluate("$('amiss').textContent"), /Selected screen unavailable/);
  console.log('Selected', names[1], 'and reported fallback to', names[0]);
});
