// The clipboard, kept the same on both sides, and files: uploaded, offered by the host and downloaded.

// ---- Clipboard ----

// The clipboard is kept the same on both sides: text, or else an image as PNG. The local one is offered whenever
// this window gains focus, and on a computer as the session starts (the browser asks for permission once), and
// what was copied remotely is written to the local clipboard. An image goes as a header, then in pieces the host
// takes one message at a time (ws.rs).
const PNG = 'image/png', IMAGE_LIMIT = 16 << 20;
// A session's `clipboard` is the text last passed, or the hash of the image; its `incoming` an image from the
// host whose pieces are coming: its size and the pieces so far.
let unwritten = null; // an image from the host the browser would not write without focus, written on the next
// What passed is noted at the pill for NOTE ms, the pill shown meanwhile: which way, and how much of what.
const NOTE = 3000;
let noting;
function noteClipboard(way, kind, amount) {
  $('note').textContent = `copied ${way} · ${kind} · ${amount}`;
  $('note').hidden = false;
  clearTimeout(noting);
  noting = setTimeout(() => $('note').hidden = true, NOTE);
  peek(NOTE);
}
const characters = text => `${[...text].length} characters`;
const hash = async blob => [...new Uint8Array(await crypto.subtle.digest('SHA-256', await blob.arrayBuffer()))].join();
async function offerClipboard() {
  const me = shown;
  try {
    const [item] = await navigator.clipboard.read();
    if (item.types.includes('text/plain')) {
      const text = await (await item.getType('text/plain')).text();
      const length = new TextEncoder().encode(JSON.stringify(['clipboard', text])).length;
      if (!text || text === me.clipboard || length > LONGEST_MESSAGE) return;
      me.clipboard = text;
      sendTo(me, 'clipboard', text);
      noteClipboard(`to ${me.machine.name}`, 'text', characters(text));
    } else if (item.types.includes(PNG)) {
      const image = await item.getType(PNG), seen = await hash(image);
      if (image.size > IMAGE_LIMIT || seen === me.clipboard) return;
      me.clipboard = seen;
      const bytes = new Uint8Array(await image.arrayBuffer());
      sendTo(me, 'clipboard', { type: PNG, size: bytes.length });
      for (let at = 0; at < bytes.length; at += LONGEST_MESSAGE) me.socket.send(tagged(CLIPBOARD, bytes.subarray(at, at + LONGEST_MESSAGE)));
      noteClipboard(`to ${me.machine.name}`, 'image', sizeText(bytes.length));
    }
  } catch {}  // not permitted, or the window is not focused
}
// Chrome encodes an image anew as it writes it, so what is then on the clipboard is noted as passed.
async function writeImage(image) {
  const me = shown;
  try {
    await navigator.clipboard.write([new ClipboardItem({ [PNG]: image })]);
    unwritten = null;
    noteClipboard(`from ${me.machine.name}`, 'image', sizeText(image.size));
    const [item] = await navigator.clipboard.read();
    me.clipboard = await hash(await item.getType(PNG));
  } catch {
    unwritten = image;
  }
}
addEventListener('focus', () => connected() && (unwritten ? writeImage(unwritten) : offerClipboard()));

// ---- Files ----

// Files go up when dropped on the page or picked with Upload: each a header, then pieces the host takes one
// message at a time, sent only while little is waiting so that keys and clicks never queue behind much of a file.
// The host saves them in its Downloads folder and puts them on its clipboard. Files copied on the host are
// offered above the pill and come down only when asked for, into a folder picked once where the browser allows
// that, else each as a download of its own.
// An upload goes at a rate that follows the connection's round trip, which keys and clicks wait behind: each
// ping that comes back within UPLOAD_DELAY ms of the quietest seen in this session raises it by a quarter, and the
// second late one in a row cuts it to UPLOAD_CUT (a single late one is as often the Wi-Fi's own stall), never
// below UPLOAD_LEAST bytes a second. Waiting for the round trip alone lets the system's own send buffer fill with
// seconds of file before a ping says so.
const UPLOAD_DELAY = 25, UPLOAD_CUT = 0.6, UPLOAD_LEAST = 256e3, UPLOAD_BACKLOG = 64 << 10;
// A session's `transfer` is what goes up or down: its way, its files, how far it is, and when it began; its
// `offer` the files the host offers: names and sizes; its `failed` why the last transfer stopped, said as a
// warning until the next begins; its `finished` what the pill says for a moment once a transfer is done; its
// `pacing` how fast an upload may go (see above).
const sizeText = bytes => bytes < 1e6 ? `${Math.max(1, Math.round(bytes / 1e3))} kB` : bytes < 1e9 ? `${(bytes / 1e6).toFixed(1)} MB` : `${(bytes / 1e9).toFixed(2)} GB`;
const plural = (count, one) => `${count} ${one}${count === 1 ? '' : 's'}`;
const pause = ms => new Promise(done => setTimeout(done, ms));
// A piece of an image or a file for the host: its kind, then its bytes.
const tagged = (kind, bytes) => { const piece = new Uint8Array(1 + bytes.length); piece[0] = kind; piece.set(bytes, 1); return piece; };
// A transfer begins: whatever went wrong with the one before is no longer said.
function beginTransfer(me, down, files) {
  me.transfer = { down, files, index: 0, done: 0, total: files.reduce((sum, file) => sum + file.size, 0), started: performance.now() };
  me.failed = '';
  showProblems();
  showTransfer();
  return me.transfer;
}

function showTransfer() {
  const { transfer, offer, finished, machine } = shown;
  document.body.classList.toggle('transferring', Boolean(transfer || finished));
  $('transfer').hidden = !transfer;
  $('offer').hidden = !offer.length || Boolean(transfer?.down);
  if (offer.length) {
    $('offer-text').textContent = `${plural(offer.length, 'file')} on ${machine.name}`;
    $('offer-size').textContent = sizeText(offer.reduce((sum, file) => sum + file.size, 0));
  }
  if (!transfer) return;
  const { down, files, index, done, total, started } = transfer;
  const seconds = (performance.now() - started) / 1000, rate = done / Math.max(seconds, 0.001);
  const left = rate > 0 ? Math.ceil((total - done) / rate) : 0;
  $('transfer-name').textContent = `${down ? 'Downloading' : 'Uploading'} ${files[Math.min(index, files.length - 1)]?.name ?? ''}`;
  $('transfer-count').textContent = files.length > 1 ? `${Math.min(index + 1, files.length)} of ${files.length}` : '';
  $('transfer-bar').style.setProperty('--done', `${total ? 100 * done / total : 100}%`);
  $('transfer-detail').textContent = `${sizeText(done)} of ${sizeText(total)} · ${sizeText(rate)}/s` +
    (seconds > 2 && left > 0 ? ` · ${left < 60 ? `${left} s` : `${Math.floor(left / 60)} min ${left % 60} s`} left` : '');
}
// What the pill adds while files go up or down, or for a moment after.
function transferWords() {
  const { transfer, failed, finished } = shown;
  if (failed) return failed.split(':')[0];
  if (finished) return finished;
  if (!transfer) return '';
  return `${transfer.down ? 'Downloading' : 'Uploading'} ${Math.floor(100 * transfer.done / Math.max(transfer.total, 1))}%`;
}
// Why the transfer under way stopped, as the pill and the menu say it.
const stopped = (me, why) => `${me.transfer?.down ? 'Download' : 'Upload'} stopped: ${why}`;
function stopTransfer(me, why = '', words = '') {
  me.transfer = null;
  me.failed = why;
  me.finished = words;
  if (words) setTimeout(() => { if (me.finished === words) { me.finished = null; showTransfer(); } }, 4000);
  showProblems();
  showTransfer();
}

async function upload(files) {
  const me = shown;
  if (!files.length || me.transfer || !connected()) return;
  // The upload belongs to this connection: a new one, after a reconnect, does not take up its pieces.
  const [mine, way] = [beginTransfer(me, false, files), me.socket];
  me.pacing.rate = 1e6;  // each upload starts gently, as the rate rose without limit while nothing went up
  const going = () => me.transfer === mine && me.socket === way && way.readyState === WebSocket.OPEN;
  for (const [index, file] of files.entries()) {
    mine.index = index;
    sendTo(me, 'file', { name: file.name, size: file.size, index, count: files.length });
    for (let at = 0; at < file.size; at += LONGEST_MESSAGE) {
      while (going() && (way.bufferedAmount > UPLOAD_BACKLOG || performance.now() < mine.next)) await pause(5);
      let bytes;
      try { bytes = going() && new Uint8Array(await file.slice(at, at + LONGEST_MESSAGE).arrayBuffer()); }
      catch (error) { if (going()) cancelTransfer(me, stopped(me, error.message)); return; }
      if (!going()) return;
      way.send(tagged(FILE, bytes));
      mine.done += bytes.length;
      mine.next = Math.max(mine.next ?? 0, performance.now()) + 1000 * bytes.length / me.pacing.rate;
    }
  }
}

// A download's `landing`: the folder picked for it, the file being written and how to finish it, and a chain
// that keeps headers and pieces in order while writing waits on the browser.
async function download() {
  const me = shown;
  if (me.transfer || !me.offer.length) return;
  let folder = null;
  try { folder = await showDirectoryPicker({ id: 'remote-desktop', mode: 'readwrite', startIn: 'downloads' }); }
  catch (error) { if (error.name === 'AbortError') return; }  // no picker in this browser: each file downloads
  beginTransfer(me, true, me.offer);
  me.landing = { folder, chain: Promise.resolve(), file: null };
  sendTo(me, 'fetch');
}
function fileComing(me, header) {
  const mine = me.landing;
  if (!mine || !me.transfer?.down) return;
  mine.chain = mine.chain.then(async () => {
    me.transfer.index = header.index;
    if (mine.folder) {
      const handle = await mine.folder.getFileHandle(header.name, { create: true });
      const writer = await handle.createWritable();
      mine.file = { header, got: 0, write: bytes => writer.write(bytes), close: () => writer.close(), abort: () => writer.abort() };
    } else {
      const parts = [];
      mine.file = {
        header, got: 0, write: bytes => parts.push(bytes), abort: () => {},
        close: () => {
          const link = Object.assign(document.createElement('a'), { download: header.name, href: URL.createObjectURL(new Blob(parts)) });
          link.click();
          setTimeout(() => URL.revokeObjectURL(link.href), 60000);
        },
      };
    }
    if (header.size === 0) await landed(me, mine);
  }).catch(error => cancelTransfer(me, stopped(me, error.message)));
}
async function landed(me, mine) {
  await mine.file.close();
  const { index, count } = mine.file.header;
  mine.file = null;
  if (index + 1 === count) {
    me.landing = null;
    stopTransfer(me, '', mine.folder ? `Downloaded to ${mine.folder.name}` : 'Downloaded');
  }
}
function pieceArrived(me, data) {
  const mine = me.landing, bytes = new Uint8Array(data, 1);
  if (!mine || !me.transfer?.down) return;
  me.transfer.done += bytes.length;
  mine.chain = mine.chain.then(async () => {
    if (!mine.file) return;
    await mine.file.write(bytes);
    mine.file.got += bytes.length;
    if (mine.file.got >= mine.file.header.size) await landed(me, mine);
  }).catch(error => cancelTransfer(me, stopped(me, error.message)));
}
function dropLanding(me) {
  me.landing?.file?.abort();
  me.landing = null;
}
function cancelTransfer(me, why = '') {
  if (!me.transfer) return;
  if (me.transfer.down) {
    sendTo(me, 'fetch', null);
    dropLanding(me);
  } else {
    sendTo(me, 'file', null);
  }
  stopTransfer(me, why);
}

// Dropping files on the page uploads them; folders are left out.
let dragging = 0;
addEventListener('dragenter', event => {
  if (!connected() || !event.dataTransfer.types.includes('Files')) return;
  event.preventDefault();
  dragging++;
  const count = event.dataTransfer.items.length;
  $('drop-text').textContent = `Upload ${count ? plural(count, 'file') : 'files'} to ${shown.machine.name}`;
  $('drop').hidden = false;
});
addEventListener('dragover', event => { if (!$('drop').hidden) event.preventDefault(); });
addEventListener('dragleave', () => { if (--dragging <= 0) [dragging, $('drop').hidden] = [0, true]; });
addEventListener('drop', event => {
  if ($('drop').hidden) return;
  event.preventDefault();
  [dragging, $('drop').hidden] = [0, true];
  const files = [...event.dataTransfer.items].filter(item => item.kind === 'file' && !item.webkitGetAsEntry()?.isDirectory).map(item => item.getAsFile());
  upload(files.filter(Boolean));
});
$('upload').onclick = () => $('upload-files').click();
$('upload-files').onchange = event => { upload([...event.target.files]); event.target.value = ''; };
$('download').onclick = download;
$('transfer-cancel').onclick = () => cancelTransfer(shown);
