// The clipboard's images through the page in headless Chrome. It connects, copies a generated PNG in the browser
// at second 3 (the page sends it when its window gains focus), and prints each second the size and hash of the
// image on the browser's clipboard, so that one the desktop copies meanwhile shows up.
// Arguments: the page's address and seconds to watch.
import { sleep, withPage } from './browser.mjs';

const [address, seconds] = process.argv.slice(2);

await withPage(address, async ({ command, evaluate }) => {
  await command('Browser.grantPermissions', { permissions: ['clipboardReadWrite', 'clipboardSanitizedWrite'] });
  await command('Emulation.setFocusEmulationEnabled', { enabled: true });
  console.log('connect:', await evaluate('login.fullscreen.checked = false; login.requestSubmit(); "submitted"'));
  const seen = `(async () => {
    try {
      const [item] = await navigator.clipboard.read();
      if (!item.types.includes('image/png')) return 'no image (' + item.types + ')';
      const image = await item.getType('image/png');
      const sum = [...new Uint8Array(await crypto.subtle.digest('SHA-256', await image.arrayBuffer()))];
      return image.size + ' bytes, ' + sum.slice(0, 6).map(byte => byte.toString(16).padStart(2, '0')).join('');
    } catch (error) { return 'nothing readable: ' + error.message; }
  })()`;
  for (let second = 1; second <= +seconds; second++) {
    await sleep(1000);
    if (second === 3) {
      console.log('  copied in the browser:', await evaluate(`(async () => {
        const drawing = new OffscreenCanvas(320, 200), pen = drawing.getContext('2d');
        for (let x = 0; x < 320; x += 8) for (let y = 0; y < 200; y += 8) {
          pen.fillStyle = 'hsl(' + ((x * 7 + y * 13) % 360) + ' 80% 50%)'; pen.fillRect(x, y, 8, 8);
        }
        await navigator.clipboard.write([new ClipboardItem({ 'image/png': await drawing.convertToBlob() })]);
        dispatchEvent(new Event('focus'));
        return ${seen};
      })()`));
    }
    const connected = await evaluate(`document.body.classList.contains('connected')`);
    console.log(String(second).padStart(3), connected ? 'connected' : 'not connected', '|', await evaluate(seen));
  }
}, { userGesture: true, awaitPromise: true });
