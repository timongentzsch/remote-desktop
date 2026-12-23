// Whether the desktop's own pointer is in the picture, on a real connection: the page moves the remote pointer
// to a place and away again and compares the picture there, round after round, so that something can be done
// to the desktop meanwhile. A pointer that the host paints, or one the desktop failed to leave out, changes
// some 150 pixels; with the page drawing the pointer itself there should be none.
// Arguments: the page's address, the Pointer setting (auto, no or yes), the Size setting, how many rounds.
import assert from 'node:assert/strict';
import { pointerPlaces, sleep, withPage } from './browser.mjs';

const [address, cursor = 'no', size = 'host', rounds = '1'] = process.argv.slice(2);
await withPage(address, async ({ connect, evaluate }) => {
  await connect(`settings.cursor.value = '${cursor}'; settings.size.value = '${size}'`);
  await sleep(6000);  // the picture is there
  assert(await evaluate('connected() && canvas.width > 300'));
  const [local, message, style] = await evaluate("[pointer.local, $('pointer-info').textContent, getComputedStyle(canvas).cursor]");
  console.log(message);
  assert.equal(style === 'none', !local || await evaluate("document.body.classList.contains('no-local-pointer')"));
  if (!message.includes('Hyprland')) {
    const viewOnly = await evaluate('problems.length > 0');
    assert.equal(local, cursor === 'no' || cursor === 'auto' && !viewOnly);
  }
  for (let round = 0; round < +rounds; round++) {
    console.log(new Date().toISOString().slice(11, 19), await evaluate(`(async () => {
      ${pointerPlaces}
      const changed = [];
      for (let turn = 0; turn < 4; turn++) {
        const here = places[turn % 2], there = places[(turn + 1) % 2];
        move(there);
        await pause(600);
        const without = patch(here);
        move(here);
        await pause(600);
        changed.push(differing(patch(here), without));
      }
      return 'picture ' + canvas.width + 'x' + canvas.height + ', pixels changed where the pointer is: ' + changed.join(' ');
    })()`));
  }
  // A delayed shape cannot unhide a streamed cursor. A reset clears the previous session's bitmap.
  const states = await evaluate(`(() => {
    const sample = () => {
      const cursor = getComputedStyle(canvas).cursor;
      return cursor.includes('data:image/') ? 'custom' : cursor;
    };
    const packet = new Uint8Array(9 + 4 * 32 * 32);
    packet[0] = POINTER;
    packet[2] = packet[4] = 32;
    packet[6] = packet[8] = 4;
    packet.fill(255, 9);
    const show = () => { pointer.update(packet.buffer); return sample(); };
    pointer.reset();
    const result = [sample(), show()];
    pointer.update(new ArrayBuffer(9));
    result.push(sample(), show());
    pointer.reset(true);
    result.push(show());
    pointer.reset();
    result.push(sample());
    return result;
  })()`);
  assert.deepEqual(states, ['default', 'custom', 'none', 'custom', 'none', 'default']);
  const messages = await evaluate(`(() => {
    const sent = [];
    socket.send = data => sent.push(JSON.parse(data));
    path?.close();
    path = null;
    // MouseEvent takes whole CSS pixels. Give the letterboxed canvas an exact centre.
    canvas.style.width = '800px';
    canvas.style.height = '600px';
    canvas.dispatchEvent(new MouseEvent('mousedown', { clientX:400, clientY:300 }));
    releaseAll();
    return sent.map(([name,x,y]) => [name,x,y]);
  })()`);
  assert.deepEqual(messages, [['move',32768,32768],['move',32768,32768],['key',272,1],['move',32768,32768],['key',272,0]]);
});
