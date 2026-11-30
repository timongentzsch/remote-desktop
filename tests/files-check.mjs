// Files through the page in headless Chrome: uploads the files given with the page's Upload control, printing
// each second the pill and the delay figure, then waits for files copied on the host to be offered and downloads
// them (each as a download of its own, as where the browser has no folder picker) into OUT.
// Arguments: the page's address, the folder to download into, then the files to upload.
import { sleep, withPage } from './browser.mjs';

const [address, out, ...files] = process.argv.slice(2);

await withPage(address, async ({ command, evaluate }) => {
  await command('Browser.setDownloadBehavior', { behavior: 'allow', downloadPath: out });
  console.log('connect:', await evaluate('login.fullscreen.checked = false; login.requestSubmit(); "submitted"'));
  const look = () => evaluate(`[$('pill-text').textContent, 'delay ' + $('now-delay').textContent,
    $('transfer').hidden ? 'no transfer' : $('transfer-name').textContent + ' ' + $('transfer-detail').textContent,
    $('offer').hidden ? 'no offer' : 'offer: ' + $('offer-text').textContent + ' ' + $('offer-size').textContent,
    $('amiss').hidden ? '' : 'warning: ' + $('amiss').textContent].join(' | ')`);
  for (let second = 1; second <= 3; second++) {
    await sleep(1000);
    console.log(String(second).padStart(3), await look());
  }
  const { root } = await command('DOM.getDocument', {});
  const { nodeId } = await command('DOM.querySelector', { nodeId: root.nodeId, selector: '#upload-files' });
  await command('DOM.setFileInputFiles', { nodeId, files });
  for (let second = 4; second <= 40; second++) {
    await sleep(1000);
    const now = await look();
    console.log(String(second).padStart(3), now);
    if (now.includes('Uploaded') || now.includes('stopped')) break;
  }
  console.log('waiting for files copied on the host');
  for (let second = 1; second <= 30; second++) {
    await sleep(1000);
    const now = await look();
    if (!now.includes('offer:')) continue;
    console.log('  ', now);
    console.log('download:', await evaluate('delete window.showDirectoryPicker; $("download").click(); "clicked"'));
    for (let more = 1; more <= 60; more++) {
      await sleep(1000);
      const then = await look();
      console.log(String(more).padStart(3), then);
      if (then.includes('Downloaded') || then.includes('stopped')) break;
    }
    break;
  }
  await sleep(1500);
}, { userGesture: true, awaitPromise: true });
