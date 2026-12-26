// ---- Sound ----

// Sound arrives as 10 ms Opus packets, each in a message of its own. It is played through an inline
// AudioWorklet jitter ring buffer when available (~16 ms target), or scheduled CUSHION seconds ahead on
// AudioBufferSourceNode as a fallback.
const CUSHION = 0.07, MAX_AHEAD = 0.15, PACKET_MICROS = 10000;
let speaker;

// Decodes and plays sound packets; null when sound is switched off or the browser cannot decode it.
function soundPlayer() {
  if (settings.sound.value !== 'on' || !window.AudioDecoder) return null;
  // Browsers only let a page play sound once the user has acted on it; connecting is such an act, and where the
  // page connected by itself, the first click or key is.
  speaker ??= new AudioContext({ sampleRate: SOUND_RATE, latencyHint: 'interactive' });
  speaker.resume();
  const session = new AbortController();
  if (speaker.state !== 'running') for (const act of ['pointerdown', 'keydown']) {
    addEventListener(act, () => speaker.resume(), { once: true, signal: session.signal });
  }
  // Closing the decoder cannot stop sources already scheduled on the shared context.
  let output, packets = 0, playAt = 0, workletNode = null, workletLoading = false;
  function silence() {
    workletNode?.port.postMessage(null);  // what it still holds is old by the time sound goes on
    output?.disconnect();
    output = null;
    playAt = 0;
  }
  if (speaker.audioWorklet && typeof AudioWorkletNode === 'function' && typeof Blob === 'function') {
    workletLoading = true;
    const code = `class Ring extends AudioWorkletProcessor {
      constructor() {
        super();
        this.cap = 4096; // ~85 ms at 48 kHz
        this.target = 768; // ~16 ms playout buffer
        this.l = new Float32Array(this.cap); this.r = new Float32Array(this.cap);
        this.rd = 0; this.wr = 0; this.len = 0; this.primed = false; this.lastL = 0; this.lastR = 0;
        this.port.onmessage = ({ data }) => {
          if (!data) { this.len = 0; this.wr = this.rd; this.primed = false; return; }
          const [pl, pr] = data, n = pl.length;
          if (this.len + n > this.cap) {
            const drop = this.len + n - this.target;
            if (drop > 0 && drop <= this.len) { this.rd = (this.rd + drop) % this.cap; this.len -= drop; }
          }
          for (let i = 0; i < n; i++) {
            const at = (this.wr + i) % this.cap;
            this.l[at] = pl[i]; this.r[at] = pr ? pr[i] : pl[i];
          }
          this.wr = (this.wr + n) % this.cap;
          this.len = Math.min(this.cap, this.len + n);
          if (!this.primed && this.len >= this.target) this.primed = true;
        };
      }
      process(_, outputs) {
        const out = outputs[0], ol = out[0], or = out[1] || out[0];
        if (!this.primed) {
          ol.fill(0); or.fill(0); return true;
        }
        const avail = Math.min(this.len, ol.length);
        for (let i = 0; i < avail; i++) {
          const at = (this.rd + i) % this.cap;
          ol[i] = this.lastL = this.l[at];
          or[i] = this.lastR = this.r[at];
        }
        this.rd = (this.rd + avail) % this.cap;
        this.len -= avail;
        // Fade out where the sound ends, and collect the buffer anew: without it every packet that is a little late
        // is heard as a gap.
        if (avail < ol.length) this.primed = false;
        for (let i = avail; i < ol.length; i++) {
          ol[i] = this.lastL *= 0.85;
          or[i] = this.lastR *= 0.85;
        }
        return true;
      }
    } registerProcessor('rd-ring', Ring);`;
    const url = URL.createObjectURL(new Blob([code], { type: 'text/javascript' }));
    speaker.audioWorklet.addModule(url).then(() => {
      URL.revokeObjectURL(url);
      if (session.signal.aborted) return;
      workletNode = new AudioWorkletNode(speaker, 'rd-ring', { outputChannelCount: [SOUND_CHANNELS] });
      workletNode.connect(speaker.destination);
      workletLoading = false;
    }).catch(() => { URL.revokeObjectURL(url); workletLoading = false; });
  }
  speaker.addEventListener('statechange', () => {
    if (speaker.state !== 'running') silence();
  }, { signal: session.signal });
  const decoder = new AudioDecoder({
    output(data) {
      if (workletNode && speaker.state === 'running') {
        const n = data.numberOfFrames, pl = new Float32Array(n);
        data.copyTo(pl, { planeIndex: 0, format: 'f32-planar' });
        let pr = null;
        const transfer = [pl.buffer];
        if (data.numberOfChannels > 1) {
          pr = new Float32Array(n);
          data.copyTo(pr, { planeIndex: 1, format: 'f32-planar' });
          transfer.push(pr.buffer);
        }
        data.close();
        workletNode.port.postMessage([pl, pr], transfer);
        return;
      }
      if (workletLoading) return data.close();
      const now = speaker.currentTime;
      if (speaker.state !== 'running' || playAt > now + MAX_AHEAD) return data.close();
      const buffer = speaker.createBuffer(data.numberOfChannels, data.numberOfFrames, data.sampleRate);
      for (let channel = 0; channel < data.numberOfChannels; channel++) {
        data.copyTo(buffer.getChannelData(channel), { planeIndex: channel, format: 'f32-planar' });
      }
      data.close();
      if (!output) {
        output = speaker.createGain();
        output.connect(speaker.destination);
      }
      // Only a gap longer than the playback queue needs the full startup cushion.
      const late = now - playAt;
      if (late > 0 || !playAt) playAt = now + (playAt && late < MAX_AHEAD ? buffer.duration / 2 : CUSHION);
      const source = speaker.createBufferSource();
      source.buffer = buffer;
      source.connect(output);
      source.start(playAt);
      playAt += buffer.duration;
    },
    error() {},
  });
  decoder.configure({ codec: 'opus', sampleRate: SOUND_RATE, numberOfChannels: SOUND_CHANNELS });
  return {
    play: packet => decoder.state === 'configured' && decoder.decode(new EncodedAudioChunk({ type: 'key', timestamp: packets++ * PACKET_MICROS, data: packet })),
    close() {
      session.abort();
      silence();
      workletNode?.disconnect();
      if (decoder.state !== 'closed') decoder.close();
    },
  };
}

// What a coding agent on the host says it is doing, for so many milliseconds, or nothing any more.
let captioned = 0;
function showCaption(words, lasting) {
  clearTimeout(captioned);
  $('caption').textContent = words ?? '';
  $('caption').hidden = !words;
  if (words) captioned = setTimeout(showCaption, lasting);
}

// ---- Pill and panel ----

// The pill slides in while the pointer is at its place on the window's edge (or on the pill itself), and for
// PEEK ms after connecting so that it is known to be there.
const EDGE = 16, PEEK = 3000, pill = $('pill');
let atEdge = false, peeking = 0;
const showPill = () => document.body.classList.toggle('pill-shown', atEdge || !!peeking);
if (!TOUCH) {
  addEventListener('pointermove', event => {
    if (!connected() || event.buttons) return;  // a drag in the remote picture is not a request for the pill
    const isTop = document.body.dataset.pin.startsWith('top');
    if (!atEdge && (isTop ? event.clientY > 80 : event.clientY < innerHeight - 80)) return;
    const box = pill.getBoundingClientRect();  // beyond the window's edge while hidden
    const near = isTop ? event.clientY < Math.max(box.bottom, 0) + EDGE : event.clientY > Math.min(box.top, innerHeight) - EDGE;
    const next = event.clientX > box.left - EDGE && event.clientX < box.right + EDGE && near;
    if (next !== atEdge) { atEdge = next; showPill(); }
  });
  document.documentElement.addEventListener('pointerleave', () => atEdge && showPill(atEdge = false));
}

function showPanel(open) {
  settings.hidden = !open;
  if (open) showAll(false);
  document.body.classList.toggle('panel-open', open);
}

function showAll(all) {
  settings.classList.toggle('all', all);
  settings.scrollTop = 0;
}
$('more').onclick = () => { showAll(true); $('back').focus(); };
$('back').onclick = () => { showAll(false); $('more').focus(); };

// The login's button while a login is out, which ends when the session begins or ends.
function setConnecting(on) {
  const button = login.querySelector('.primary');
  button.disabled = on;
  button.ariaBusy = on;
  button.textContent = on ? 'Connecting' : 'Connect';
}

// `problem` is said under the login, in the warning's colour where it is the host's (`warning`).
function setConnected(on, problem = '', warning = false) {
  document.body.classList.toggle('connected', on);
  setConnecting(false);
  if (on) {
    if (settings.closest('.connect')) {  // from the login; a reconnect leaves the panel as it is
      $('offer').after(settings);
      showPanel(false);
    }
    clearTimeout(peeking);
    peeking = setTimeout(() => showPill(peeking = 0), PEEK);
    showPill();
  } else {
    displayFallback = false;
    document.body.classList.remove('slow', 'waiting');
    $('hud').hidden = true;
    showPanel(false);
    $('options').append(settings);
    settings.hidden = false;
  }
  showDisplay();
  $('summary').textContent = problem;
  $('summary').classList.toggle('problem', !!problem);
  $('summary').classList.toggle('warning', warning);
}

// The version that runs, and a newer one with its release notes, in the login page's corner only. Hovering the
// newer one says whether the host installs it by itself.
$('running').textContent = document.documentElement.dataset.version ?? '';
function showNewer(version, automatic) {
  const link = $('newer-here');
  link.textContent = version;
  link.href = `https://github.com/timongentzsch/remote-desktop/releases/tag/v${version}`;
  link.title = automatic ? 'The host installs it once nobody is connected.' : 'On the host, run: remote-desktop update';
  link.hidden = !version;
}

// Refreshes the pill and the panel: `frames` drawn in the last second, where the delay went (`parts`, in ms),
// the video's bitrate as `received` of what the host `allowed`, in kbit/s, and whether the link is what holds
// it there. Below SLOW_RATE that shows in the picture, and is said.
const SLOW_RATE = 3000;
const statOut = {
  fps: $('now-fps'), delay: $('now-delay'), bitrate: $('now-bitrate'),
  picture: $('now-picture'), notice: $('notice'), pillText: $('pill-text'),
  bars: Object.fromEntries(['encode', 'send', 'network', 'decode'].map(name => [
    name, { bar: settings.querySelector(`.bar .${name}`), out: settings.querySelector(`output.${name}`) },
  ])),
};
let colourDetail = 'full';  // as the stream's latest decoder configuration says
function showStatistics(frames, parts, received, allowed, heldBack, way) {
  const delay = Math.round(parts.encode + parts.send + parts.network + parts.decode);
  const slow = heldBack && allowed < SLOW_RATE;
  const mbps = kbps => (kbps / 1000).toFixed(1) + ' Mbit/s';
  const rate = mbps(received), limit = mbps(allowed);
  document.body.classList.toggle('slow', slow);
  $('health').textContent = slow ? 'Slow connection' : 'Good connection';
  statOut.fps.textContent = `${frames} fps`;
  statOut.delay.textContent = `${delay} ms`;
  statOut.bitrate.textContent = rate;
  const [width, height, ratio] = clientWindow ?? [];
  const requested = clientWindow &&
    (Math.abs(sourceSize.width - width * ratio) > 1 || Math.abs(sourceSize.height - height * ratio) > 1)
    ? ` (browser requested ${Math.round(width * ratio)} × ${Math.round(height * ratio)})` : '';
  const percent = Math.round(ratio * 100);
  const scale = Number.isFinite(windowsScale) ? `, Windows scale ${windowsScale}%${windowsScale !== percent ? ` (${percent}% requested)` : ''}` : '';
  const extra = [
    host.encoder,
    host.loss > 0 ? `loss ${host.loss.toFixed(1)}%` : '',
    Number.isFinite(host.rttMin) ? `RTT ${Math.round(host.rttMin)}/${Math.round(parts.network * 2)} ms` : '',
    pacingStats.p99 > 0 ? `1% low ${Math.round(pacingStats.low1)} fps (p95 ${pacingStats.p95.toFixed(1)} / p99 ${pacingStats.p99.toFixed(1)} ms)` : '',
    pacingStats.drops > 0 ? `drops ${pacingStats.drops}` : '',
    displayHz ? `${displayHz} Hz` : '',
  ].filter(Boolean).join(' · ');
  statOut.picture.textContent =
    `${canvas.width} × ${canvas.height}${requested}${scale}, ${colourDetail} colour detail, ${way}, up to ${limit}${extra ? `, ${extra}` : ''}`;
  statOut.notice.textContent = `This connection carries about ${limit}. Moving pictures are softened so the session stays responsive.`;
  // A phone's pill is short enough to leave the trackpad's buttons beside it free; in the trackpad's column it
  // says only what the menu below it does not: no way, a state without its numbers, a transfer alone.
  const side = document.body.classList.contains('side');
  const transferring = transferWords(), viewOnly = problems.length > 0;
  const numbers = [`${frames} fps`, `${delay} ms`, !TOUCH && rate, !side && way];
  if (viewOnly && (side || TOUCH)) numbers.length = side ? 0 : 1;
  const shown = slow ? ['Slow link', !side && limit] : side && transferring ? [transferring] :
    [viewOnly && 'View only', ...numbers, transferring];
  statOut.pillText.textContent = shown.filter(Boolean).join(' / ');
  showTransfer();
  for (const name of ['encode', 'send', 'network', 'decode']) {
    const value = parts[name], el = statOut.bars[name];
    el.bar.style.setProperty('--weight', Math.max(value, 0.5));
    el.out.textContent = value.toFixed(value < 10 ? 1 : 0);
  }
  const hudEl = $('hud');
  if (settings.numbers.value === 'detailed' && connected()) {
    hudEl.hidden = false;
    hudEl.classList.toggle('bad', slow || (host.loss || 0) >= 5);
    hudEl.classList.toggle('warn', !slow && ((host.loss || 0) >= 1 || delay >= 45 || pacingStats.drops > 2));
    const partsHud = [
      pacingStats.low1 > 0 ? `${frames} fps (1% ${Math.round(pacingStats.low1)})` : `${frames} fps`,
      `${delay} ms (enc ${parts.encode.toFixed(1)} / net ${parts.network.toFixed(1)} / dec ${parts.decode.toFixed(1)})`,
      `${(received / 1000).toFixed(1)}/${(allowed / 1000).toFixed(1)} Mbit/s`,
      host.encoder || colourDetail,
      way,
      host.loss > 0 ? `loss ${host.loss.toFixed(1)}%` : '',
      pacingStats.drops > 0 ? `drops ${pacingStats.drops}` : '',
    ].filter(Boolean);
    const dot = document.createElement('span');
    dot.className = 'dot';
    dot.setAttribute('aria-hidden', 'true');
    hudEl.replaceChildren(dot, document.createTextNode(partsHud.join(' · ')));
  }
}

// ---- Clipboard ----

// The clipboard is kept the same on both sides: text, or else an image as PNG. The local one is offered whenever
// this window gains focus, and on a computer as the session starts (the browser asks for permission once), and
// what was copied remotely is written to the local clipboard. An image goes as a header, then in pieces the host
// takes one message at a time (ws.rs).
const PNG = 'image/png', IMAGE_LIMIT = 16 << 20;
let clipboard = '';   // the text last passed, or the hash of the image
let unwritten = null; // an image from the host the browser would not write without focus, written on the next
let incoming = null;  // an image from the host whose pieces are coming: its size and the pieces so far
const hashBytes = async buffer => [...new Uint8Array(await crypto.subtle.digest('SHA-256', buffer))].join();
const hash = async blob => hashBytes(await blob.arrayBuffer());
async function offerClipboard() {
  const way = socket;
  try {
    const [item] = await navigator.clipboard.read();
    if (item.types.includes('text/plain')) {
      const text = await (await item.getType('text/plain')).text();
      if (!canSend(way) || !text || text === clipboard || text.length > LONGEST_MESSAGE) return;
      const message = JSON.stringify(['clipboard', text]);
      if (utf8.encode(message).length > LONGEST_MESSAGE) return;
      sendTo(way, message);
      clipboard = text;
    } else if (item.types.includes(PNG)) {
      const image = await item.getType(PNG);
      if (image.size > IMAGE_LIMIT) return;
      const buffer = await image.arrayBuffer(), seen = await hashBytes(buffer);
      if (seen === clipboard || !canSend(way)) return;
      const bytes = new Uint8Array(buffer);
      clipboard = seen;
      send('clipboard', { type: PNG, size: bytes.length });
      for (let at = 0; at < bytes.length; at += LONGEST_MESSAGE) sendTo(way, tagged(CLIPBOARD, bytes.subarray(at, at + LONGEST_MESSAGE)));
    }
  } catch {}  // not permitted, or the window is not focused
}
// Chrome encodes an image anew as it writes it, so what is then on the clipboard is noted as passed.
async function writeImage(image) {
  try {
    await navigator.clipboard.write([new ClipboardItem({ [PNG]: image })]);
    unwritten = null;
    const [item] = await navigator.clipboard.read();
    clipboard = await hash(await item.getType(PNG));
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
// Limit queued upload bytes so input can get through. Raise the rate on timely pings and cut it
// after two consecutive delays above the best RTT of this session.
const UPLOAD_DELAY = 25, UPLOAD_GAIN = 1.25, UPLOAD_CUT = 0.6, UPLOAD_LEAST = 256e3, UPLOAD_BACKLOG = 64 << 10;
const UPLOAD_START = 1e6, UPLOAD_POLL = 5;
let transfer = null;   // what goes up or down: its way, its files, how far it is, and when it began
let offer = [];        // the files the host offers: names and sizes
let failed = '';       // why the last transfer stopped, said as a warning until the next begins
let finished = null;   // what the pill says for a moment once a transfer is done
const sizeText = bytes => bytes < 1e6 ? `${Math.max(1, Math.round(bytes / 1e3))} kB` : bytes < 1e9 ? `${(bytes / 1e6).toFixed(1)} MB` : `${(bytes / 1e9).toFixed(2)} GB`;
const plural = (count, one) => `${count} ${one}${count === 1 ? '' : 's'}`;
const pause = ms => new Promise(done => setTimeout(done, ms));
const hostName = location.hostname.split('.')[0];
// A piece of an image or a file for the host: its kind, then its bytes (reuses one buffer across ws.send).
const uploadChunk = new Uint8Array(1 + LONGEST_MESSAGE);
const tagged = (kind, bytes) => { uploadChunk[0] = kind; uploadChunk.set(bytes, 1); return uploadChunk.subarray(0, 1 + bytes.length); };
// A transfer begins: whatever went wrong with the one before is no longer said.
function beginTransfer(down, files) {
  transfer = { down, files, index: 0, done: 0, total: files.reduce((sum, file) => sum + file.size, 0), started: performance.now() };
  failed = '';
  showProblems();
  showTransfer();
  return transfer;
}

function showTransfer() {
  document.body.classList.toggle('transferring', Boolean(transfer || finished));
  $('transfer').hidden = !transfer;
  $('offer').hidden = !offer.length || Boolean(transfer?.down);
  if (offer.length) {
    $('offer-text').textContent = `${plural(offer.length, 'file')} on ${hostName}`;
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
  if (failed) return failed.split(':')[0];
  if (finished) return finished;
  if (!transfer) return '';
  return `${transfer.down ? 'Downloading' : 'Uploading'} ${Math.floor(100 * transfer.done / Math.max(transfer.total, 1))}%`;
}
// Why the transfer under way stopped, as the pill and the menu say it.
const stopped = why => `${transfer?.down ? 'Download' : 'Upload'} stopped: ${why}`;
function stopTransfer(why = '', words = '') {
  transfer = null;
  failed = why;
  finished = words;
  if (words) setTimeout(() => { if (finished === words) { finished = null; showTransfer(); } }, 4000);
  showProblems();
  showTransfer();
}

async function upload(files) {
  if (!files.length || transfer || !connected()) return;
  // The upload belongs to this connection: a new one, after a reconnect, does not take up its pieces.
  const mine = beginTransfer(false, files), way = socket;
  mine.rate = UPLOAD_START;
  const going = () => transfer === mine && canSend(way);
  for (const [index, file] of files.entries()) {
    mine.index = index;
    send('file', { name: file.name, size: file.size, index, count: files.length });
    for (let at = 0; at < file.size; at += LONGEST_MESSAGE) {
      while (going() && (way.bufferedAmount > UPLOAD_BACKLOG || performance.now() < mine.next)) await pause(UPLOAD_POLL);
      let bytes;
      try { bytes = going() && new Uint8Array(await file.slice(at, at + LONGEST_MESSAGE).arrayBuffer()); }
      catch (error) { if (going()) cancelTransfer(stopped(error.message)); return; }
      if (!going()) return;
      sendTo(way, tagged(FILE, bytes));
      mine.done += bytes.length;
      mine.next = Math.max(mine.next ?? 0, performance.now()) + 1000 * bytes.length / mine.rate;
    }
  }
}

// A download: the folder picked for it, the file being written and how to finish it, and a chain that keeps
// headers and pieces in order while writing waits on the browser.
let landing = null;
async function download() {
  if (transfer || !offer.length) return;
  let folder = null;
  try { folder = await showDirectoryPicker({ id: 'remote-desktop', mode: 'readwrite', startIn: 'downloads' }); }
  catch (error) { if (error.name === 'AbortError') return; }  // no picker in this browser: each file downloads
  beginTransfer(true, offer);
  landing = { folder, chain: Promise.resolve(), file: null };
  send('fetch');
}
// A file of its own in `folder`: one that is there already is kept, and the new one gets a number.
async function newFile(folder, name) {
  const dot = name.lastIndexOf('.'), end = dot > 0 ? dot : name.length;
  for (let n = 0; ; n++) {
    const free = n ? `${name.slice(0, end)} (${n})${name.slice(end)}` : name;
    try { await folder.getFileHandle(free); }
    catch (error) {
      if (error.name === 'NotFoundError') return folder.getFileHandle(free, { create: true });
      if (error.name !== 'TypeMismatchError') throw error;  // a folder of that name
    }
  }
}
function fileComing(header) {
  const mine = landing;
  if (!mine || !transfer?.down) return;
  mine.chain = mine.chain.then(async () => {
    transfer.index = header.index;
    if (mine.folder) {
      const handle = await newFile(mine.folder, header.name);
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
    if (header.size === 0) await landed(mine);
  }).catch(error => cancelTransfer(stopped(error.message)));
}
async function landed(mine) {
  await mine.file.close();
  const { index, count } = mine.file.header;
  mine.file = null;
  if (index + 1 === count) {
    landing = null;
    stopTransfer('', mine.folder ? `Downloaded to ${mine.folder.name}` : 'Downloaded');
  }
}
function pieceArrived(data) {
  const mine = landing, bytes = new Uint8Array(data, 1);
  if (!mine || !transfer?.down) return;
  transfer.done += bytes.length;
  mine.chain = mine.chain.then(async () => {
    if (!mine.file) return;
    await mine.file.write(bytes);
    mine.file.got += bytes.length;
    if (mine.file.got >= mine.file.header.size) await landed(mine);
  }).catch(error => cancelTransfer(stopped(error.message)));
}
function dropLanding() {
  landing?.file?.abort();
  landing = null;
}
function cancelTransfer(why = '') {
  if (!transfer) return;
  if (transfer.down) {
    send('fetch', null);
    dropLanding();
  } else {
    send('file', null);
  }
  stopTransfer(why);
}

// Dropping files on the page uploads them; folders are left out.
let dragging = 0;
addEventListener('dragenter', event => {
  if (!connected() || !event.dataTransfer.types.includes('Files')) return;
  event.preventDefault();
  dragging++;
  const count = event.dataTransfer.items.length;
  $('drop-text').textContent = `Upload ${count ? plural(count, 'file') : 'files'} to ${hostName}`;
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
$('transfer-cancel').onclick = () => cancelTransfer();

// ---- Session ----

// A session that ends without being asked to is taken up again, a try a second for RETRY ms: the host may
// have restarted, or have handed over between the login screen and the desktop behind it.
const RETRY = 30000, RECONNECT = 1000;  // ms
let retryUntil = 0, leaving = false;
let hearing = null;  // switches the session's sound on or off
// What the host says is wrong with it: what keeps it from controlling its desktop (`problems`, while that is
// so), and why it does not show its screen (`ended`, until it shows it again). Both stand at the menu's top.
let problems = [], ended = '';
function showProblems() {
  const said = [...problems, ended, failed, displayWarning].filter(Boolean);
  $('amiss').textContent = said.join('\n');
  $('amiss').hidden = !said.length;
  document.body.classList.toggle('warned', said.length > 0);
}

const STATUS = 50;  // ms between delivery reports

let sourceSize = canvas;
const pictureScale = (width, height, source = canvas) => Math.min(width / source.width, height / source.height);

// The host decides who draws the pointer. A temporarily hidden shape never changes that decision.
const pointer = (() => {
  const MIN_SIDE = 20, MAX_SIDE = 64, MAX_BITMAP = 128, HEADER = 9;
  const point = $('point'), info = $('pointer-info');
  const sprite = document.createElement('canvas'), spriteCtx = sprite.getContext('2d');
  const image = document.createElement('canvas'), imageCtx = image.getContext('2d');
  const urlCache = new Map();
  let streamed, shape, hidden, shared;
  const hashShape = (pixels, w, h, hx, hy) => {
    let hash = 2166136261 ^ w ^ (h << 8) ^ (hx << 16) ^ (hy << 24);
    for (let i = 0; i < pixels.length; i += 4) {
      hash = Math.imul(hash ^ pixels[i] ^ (pixels[i + 1] << 8) ^ (pixels[i + 2] << 16) ^ (pixels[i + 3] << 24), 16777619);
    }
    return (hash >>> 0).toString(36) + ':' + w + 'x' + h + ':' + hx + ',' + hy;
  };
  const cacheUrl = (key, make) => {
    if (urlCache.has(key)) {
      const hit = urlCache.get(key);
      urlCache.delete(key);
      urlCache.set(key, hit);
      return hit;
    }
    const url = make();
    if (urlCache.size >= 32) urlCache.delete(urlCache.keys().next().value);
    urlCache.set(key, url);
    return url;
  };
  function describe(global = shared) {
    shared = global;
    const local = 'Drawn by this device: it moves at once, in the host’s shape where that is known.';
    const video = 'Drawn by the host: it comes with the video.';
    const preferred = settings.cursor.value;
    const auto = 'Automatic: this device draws it, or the host while you can only watch.';
    const choice = preferred === 'auto' ? auto : preferred === 'yes' ? video : local;
    let active = streamed ? video : local;
    const note = shared ? ' Hyprland shares one mode across viewers. Drawn here, it is hidden on the host.' : '';
    if (TOUCH && shared) active = streamed ? 'Drawn by the host.' : 'Drawn by this device.';
    info.textContent = (connected() ? active : choice) + note;
  }
  function resize() {
    if (!shape || hidden || streamed) return;
    const { width, height, x, y } = shape;
    const rect = canvas.getBoundingClientRect(), side = Math.max(width, height);
    const scale = clamp(pictureScale(rect.width, rect.height, sourceSize), MIN_SIDE / side, MAX_SIDE / side);
    const tip = [x, y].map(n => Math.round(n * scale));
    // Keep the native CSS cursor, even on high-DPI displays. Rebuild only when its bitmap changes size.
    const density = Math.min(devicePixelRatio, MAX_BITMAP / (side * scale));
    const w = Math.max(1, Math.round(width * scale * density)), h = Math.max(1, Math.round(height * scale * density));
    if (!shape.url || sprite.width !== w || sprite.height !== h) {
      const key = shape.key ? `${shape.key}@${w}x${h}` : '';
      sprite.width = w;
      sprite.height = h;
      spriteCtx.drawImage(image, 0, 0, w, h);
      shape.url = key ? cacheUrl(key, () => sprite.toDataURL()) : sprite.toDataURL();
    }
    canvas.style.setProperty('--pointer', `image-set(url(${shape.url}) ${density}x) ${tip.join(' ')}, default`);
  }
  function reset(inVideo = false, global = shared) {
    streamed = inVideo;
    shape = null;
    hidden = false;
    canvas.style.removeProperty('--pointer');
    point.removeAttribute('style');
    if (viewport) pan();
    document.body.classList.toggle('no-local-pointer', streamed);
    describe(global);
  }
  function update(data) {
    if (streamed || data.byteLength < HEADER) return;
    const head = new Uint8Array(data, 0, HEADER);
    const width = read16(head, 1), height = read16(head, 3), x = read16(head, 5), y = read16(head, 7);
    if (data.byteLength !== HEADER + width * height * 4) return;
    hidden = !width || !height;
    document.body.classList.toggle('no-local-pointer', hidden);
    if (hidden) return;
    if (image.width !== width) image.width = width;
    if (image.height !== height) image.height = height;
    const pixels = new Uint8ClampedArray(data, HEADER);
    const key = hashShape(pixels, width, height, x, y);
    imageCtx.putImageData(new ImageData(pixels, width, height), 0, 0);
    const hotX = Math.min(x, width - 1), hotY = Math.min(y, height - 1);
    if (TOUCH) {
      // Anchor the bitmap at its hotspot so zooming never moves the click target.
      const url = cacheUrl('t:' + key, () => image.toDataURL());
      Object.assign(point.style, { width: width + 'px', height: height + 'px', backgroundImage: `url(${url})`,
        transformOrigin: `${hotX}px ${hotY}px`, translate: `-${hotX}px -${hotY}px` });
      return;
    }
    shape = { width, height, x: hotX, y: hotY, key };
    resize();
  }
  return { reset, update, resize, describe, get local() { return !streamed; } };
})();

// On a phone the picture is placed so that the remote pointer is in the middle of
// what is seen of it: the part of the window that the phone's keyboard, the key bar and the trackpad leave. The
// trackpad is below the picture, or beside it in a window wider than tall: a column of what the picture leaves of
// the width at the window's full height, at least SIDE_LEAST px wide. Where the phone's keyboard leaves less than
// CRAMPED px above the key bar, there is no trackpad. At `zoom` 1 the whole picture fits there, in the middle of
// what it does not fill. Zoomed in, the picture stays where it is near its edges and the pointer leaves the
// middle instead, so that nothing beside it is seen.
const SIDE_LEAST = 260, CRAMPED = 120;
// Keep both positions normalised so a change of stream resolution cannot move the grab point.
const CENTRE = { x: .5, y: .5 };
let aim = CENTRE, shownAt = aim, zoom = 1, positioned = false;
let viewport;
function place() {
  if (TOUCH) {
    const seen = visualViewport, root = document.documentElement.style, keybar = $('keybar').offsetHeight;
    root.setProperty('--above', `${seen.offsetTop}px`);
    root.setProperty('--below', `${Math.max(innerHeight - seen.height - seen.offsetTop, 0)}px`);
    const cramped = seen.height - keybar < CRAMPED, side = !cramped && innerWidth > innerHeight;
    document.body.classList.toggle('cramped', cramped);
    const column = Math.round(Math.max(innerWidth - (seen.height - keybar) * canvas.width / canvas.height, SIDE_LEAST));
    document.body.classList.toggle('side', side);
    root.setProperty('--side', `${column}px`);
    const width = side ? innerWidth - column : innerWidth;
    const under = side || cramped ? keybar : $('pad').offsetHeight + keybar, height = Math.max(seen.height - under, 1);
    const scale = pictureScale(width, height) * zoom;
    viewport = { width, height, top: seen.offsetTop, scale, w: canvas.width * scale, h: canvas.height * scale };
    root.setProperty('--pad', `${under}px`);
    $('fit').hidden = zoom === 1;
    pan();
  }
  pointer.resize();
}
// No layout reads on the motion path. Move the picture and pointer together, clamping at the edges.
const pointEl = $('point');
function pan(position = shownAt) {
  shownAt = position;
  const { width, height, top, scale, w, h } = viewport;
  const begin = (room, size, tip) => size <= room ? (room - size) / 2 : clamp(room / 2 - tip, room - size, 0);
  const px = shownAt.x * w, py = shownAt.y * h;
  const x = begin(width, w, px), y = top + begin(height, h, py);
  canvas.style.transform = `translate(${x}px, ${y}px) scale(${scale})`;
  // Pointer dimensions are in host pixels, even when the video is downsampled.
  pointEl.style.transform = `translate(${x + px}px, ${y + py}px) scale(${w / sourceSize.width}, ${h / sourceSize.height})`;
}
addEventListener('resize', place);
visualViewport.addEventListener('resize', place);
visualViewport.addEventListener('scroll', place);

// Limit the video, never the shared desktop. Keep the same ceiling through rotation and local zoom.
const PHONE_LIMITS = { auto: 1920, compact: 1280 };
function videoSize() {
  const size = settings.size.value;
  const display = Math.round(Math.max(screen.width, screen.height) * devicePixelRatio);
  const limit = TOUCH && PHONE_LIMITS[size];
  return limit ? { size: 'auto', display: Math.min(display, limit) } : { size, display };
}

// Only Client asks the host to resize the desktop when the browser window changes.
const WINDOW_SETTLE = 300;
const windowSize = () => [innerWidth, innerHeight, devicePixelRatio];
let resizing, clientWindow, windowsScale;
function resizeWindow() {
  if (!clientWindow) return;
  clearTimeout(resizing);
  resizing = setTimeout(() => {
    const next = windowSize();
    if (next.some((value, i) => value !== clientWindow[i])) send('window', clientWindow = next);
  }, WINDOW_SETTLE);
}
addEventListener('resize', resizeWindow);

// Detect actual monitor refresh rate (snapped to standard rates) so host adapt.rs uses integer divisors.
let displayHz = 0, pacingStats = { p95: 0, p99: 0, low1: 0, drops: 0 };
const STD_HZ = [60, 75, 90, 120, 144, 165, 240];
function detectDisplayHz() {
  if (typeof requestAnimationFrame !== 'function') return;
  const deltas = [];
  let last = 0, n = 0;
  const step = ts => {
    if (last && ts > last) deltas.push(ts - last);
    last = ts;
    if (++n < 31) return requestAnimationFrame(step);
    if (deltas.length < 10) return;
    deltas.sort((a, b) => a - b);
    const raw = 1000 / deltas[Math.floor(deltas.length / 2)];
    const snapped = STD_HZ.find(hz => Math.abs(raw - hz) / hz <= 0.03) ?? Math.round(raw);
    if (snapped >= 30 && snapped <= 480 && snapped !== displayHz) {
      displayHz = snapped;
      if (connected() && lastDisplaySent) send('display', lastDisplaySent, displayHz);
    }
  };
  requestAnimationFrame(step);
}
detectDisplayHz();

// Live viewport & pinch-zoom tracking: report effective target longest edge when it shifts >8%.
let lastDisplaySent = 0, displayTimer = 0;
function reportDisplay() {
  if (!connected() || settings.size.value === 'host') return;
  clearTimeout(displayTimer);
  displayTimer = setTimeout(() => {
    const base = Math.round(Math.max(innerWidth, innerHeight) * devicePixelRatio * (TOUCH ? zoom : 1));
    const cap = TOUCH && PHONE_LIMITS[settings.size.value];
    const next = Math.max(360, cap && zoom <= 1.05 ? Math.min(base, cap) : base);
    if (!lastDisplaySent || Math.abs(next - lastDisplaySent) / lastDisplaySent > 0.08) {
      lastDisplaySent = next;
      send('display', next, displayHz);
    }
  }, 250);
}
if (typeof ResizeObserver === 'function') new ResizeObserver(reportDisplay).observe(document.documentElement);
visualViewport?.addEventListener('resize', reportDisplay);

const openSocket = () => new WebSocket('/ws');
// Opens a session with the current settings, replacing any existing one.
function connect(retrying = false) {
  stop?.();
  moveKind = FIRST_MOVE;
  aim = shownAt = CENTRE;
  dragWait = DRAG_WAIT;
  positioned = false;
  sourceSize = canvas;
  clientWindow = null;
  windowsScale = undefined;
  leaving = false;
  pointer.reset(settings.cursor.value === 'yes');
  const ws = socket = openSocket();
  // Retry HEVC failures with H.264, the last available codec.
  let undecoded = false;
  const onDecodeFail = failedCodec => {
    if (failedCodec === 'hevc' || failedCodec === true) decodesHevc = Promise.resolve(false);
    else if (failedCodec === 'av1') decodesAv1 = Promise.resolve(false);
    else undecoded = true;
    ws.close();
  };
  const video = videoPlayer(onDecodeFail);
  let sound = soundPlayer(), sends = false;
  // Muting takes effect here at once. The host sends no sound to a session that began without it.
  hearing = on => {
    if (on && !sends) return connect();
    sound?.close();
    sound = soundPlayer();
  };
  let live = false, refused = false;
  greeted = false;
  let bytes = 0, received = 0, roundTrip = 0, quietest = Infinity;
  let host = { encode: 0, send: 0, kbps: 0, heldBack: false };  // what the host reports once a second
  // After UDP falls back to the WebSocket, wait for a new decoder configuration.
  let byUdp = false, awaited = false;
  const joiner = pieceJoiner(piece => { byUdp = udpReady = true; show(piece); }, () => path?.say(...joiner.status()));
  // Each UDP audio bundle starts with the oldest packet number. Skip copies already played.
  let heard = -1;
  function hear(datagram) {
    const view = new DataView(datagram.buffer, datagram.byteOffset, datagram.byteLength);
    const header = 1 + Uint32Array.BYTES_PER_ELEMENT, prefix = Uint16Array.BYTES_PER_ELEMENT;
    if (view.byteLength < header) return;
    let number = view.getUint32(1);
    for (let at = header; at + prefix <= view.byteLength; number++) {
      const length = view.getUint16(at);
      at += prefix;
      if (!length || at + length > view.byteLength) return;
      if (number > heard) {
        sound?.play(datagram.subarray(at, at + length));
        heard = number;
      }
      at += length;
    }
  }
  function goLive() {
    if (live) return;
    live = true;
    retryUntil = 0;
    ended = '';
    showProblems();
    document.body.classList.remove('waiting');
    setConnected(true);
    if (TOUCH) place();  // remeasure the trackpad even when reconnecting at the same resolution
    // Kept in this browser so the next visit only needs a click. Anyone using this browser profile can read it.
    try { localStorage.password = login.password.value; } catch {}
    // A phone asks before the page reads its clipboard: not as the session starts, over the picture, but
    // when the page is come back to, as after copying in another app.
    if (!TOUCH) offerClipboard();
  }
  function show(piece) {
    goLive();
    video.feed(piece);
  }

  // Report RTT and received bytes for rate control while the tab is visible.
  let pixelRatio = devicePixelRatio;
  let alternate = false;
  const ping = setInterval(() => {
    // TCP relies on timely byte counts. UDP has independent delivery feedback.
    if (!document.hidden) path?.say(...joiner.status());
    alternate = !alternate;
    if (alternate && (byUdp || document.hidden || !bytes)) return;
    // Moving to another monitor can change pixel density without a window resize event.
    if (pixelRatio !== devicePixelRatio) {
      pixelRatio = devicePixelRatio;
      pointer.resize();
      resizeWindow();
    }
    send('ping', performance.now(), document.hidden ? 0 : Math.round(roundTrip), document.hidden ? 0 : received);
  }, STATUS);
  let reported = performance.now();
  const report = setInterval(() => {
    const now = performance.now(), elapsed = now - reported;
    const kbps = bytes * 8 / elapsed;
    reported = now;
    bytes = 0;
    const { frames, decode, p95, p99, low1, drops } = video.measure();
    pacingStats = { p95, p99, low1, drops };
    if (!live || !host.kbps) return;
    // An isolated keyframe after idle is a poor estimate of sustained decode cost.
    if (frames > 1) send('decode', Math.round(decode * 1000));
    showStatistics(Math.round(frames * 1000 / elapsed), { encode: host.encode, send: host.send, network: roundTrip / 2, decode }, kbps, host.kbps, host.heldBack, byUdp ? 'UDP' : 'TCP');
  }, 1000);

  // What the host says in text messages, which are [kind, ...values], and what it sends besides video.
  const told = {
    refused() { refused = true; },
    cursor: pointer.reset,
    size(width, height) { sourceSize = { width, height }; place(); },
    scale(percent) { windowsScale = percent; },
    caption: showCaption,
    // A newer version of the host than the one that runs, and whether that one installs it by itself.
    update: showNewer,
    problems(list) { problems = list; showProblems(); },
    ended(reason) { ended = `The host does not show its screen: ${reason}`; showProblems(); },
    ping(sent) {
      roundTrip = performance.now() - sent;
      dragWait = clamp(DRAG_TRIPS * roundTrip, DRAG_WAIT, MAX_DRAG_WAIT);
      quietest = Math.min(quietest, roundTrip);
      if (!transfer || transfer.down) return;
      const late = roundTrip > quietest + UPLOAD_DELAY;
      if (!late) transfer.rate *= UPLOAD_GAIN;
      else if (transfer.late) transfer.rate = Math.max(UPLOAD_LEAST, transfer.rate * UPLOAD_CUT);
      transfer.late = late;
    },
    stats(encode, send, kbps, heldBack, encoder = '', loss = 0) { host = { encode, send, kbps, heldBack, encoder, loss, rttMin: quietest < Infinity ? quietest : undefined }; },
    // Files copied on the host, which may be downloaded; the header of one coming down; one saved on the host
    // from an upload; and why an upload or download stopped.
    files(list) { offer = list; showTransfer(); },
    file: fileComing,
    saved({ folder, index, count }) {
      if (!transfer || transfer.down) return;
      transfer.index = index + 1;
      if (index + 1 === count) stopTransfer('', `Uploaded to ${folder}`);
    },
    'file-failed'(reason) { stopTransfer(stopped(reason)); },
    clipboard(clip) {
      if (typeof clip === 'string') navigator.clipboard.writeText(clipboard = clip).catch(() => {});
      else if (clip.type === PNG) incoming = { size: clip.size, pieces: [], got: 0 };
    },
    display(kind, fallback) {
      displayKind = kind;
      displayFallback = fallback;
      showDisplay();
    },
    screens(...list) { if (!virtualDisplay()) listScreens(...list); },
    // Where to reach the host's UDP side, and the token that says there which session this is.
    udp(port, fingerprint, token) {
      path?.close();
      path = workerDatagramPath(port, fingerprint, token,
        piece => { byUdp = udpReady = true; show(piece); },
        (frame, move, ms, mode) => {
          byUdp = udpReady = true;
          goLive();
          video.presentFrame(frame, move, ms, mode);
        },
        byte => { byUdp = udpReady = true; video.noteConfig(byte); },
        hear,
        n => { bytes += n; },
        () => send('udp'),
        onDecodeFail);
      if (!path) {
        path = datagramPath(port, fingerprint, token, datagram => {
          if (datagram[0] === SOUND) return hear(datagram);
          if (datagram[0] !== VIDEO) return;  // padding is only there to show the host what the link carries
          bytes += datagram.length;
          joiner.take(datagram);
        }, () => send('udp'));
      }
    },
    // Video is back on the WebSocket ("tcp"); over UDP it would go on with piece `next`.
    path(next) { [byUdp, udpReady, awaited] = [false, false, true]; joiner.restart(next); path?.restart?.(next); },
  };
  const carried = {
    [SOUND](data) { sound?.play(new Uint8Array(data, 1)); },
    [FILE]: pieceArrived,
    [CLIPBOARD](data) {
      if (!incoming) return;
      incoming.pieces.push(new Uint8Array(data, 1));
      incoming.got += data.byteLength - 1;
      if (incoming.got < incoming.size) return;
      if (incoming.got === incoming.size) writeImage(new Blob(incoming.pieces, { type: PNG }));
      incoming = null;
    },
    [POINTER]: pointer.update,
  };
  ws.binaryType = 'arraybuffer';
  ws.onopen = async () => {
    const hevc = await decodesHevc, hevc444 = await decodesHevc444, hevc10 = await decodesHevc10, av1 = await decodesAv1;
    if (socket !== ws || ws.readyState !== WebSocket.OPEN) return;
    const hello = {
      password: login.password.value, window: windowSize(), hevc, hevc444, hevc10, av1, touch: TOUCH, displayHz,
      ...Object.fromEntries(new FormData(settings)), ...videoSize(),
    };
    if (!unpacker) hello.chroma = REDUCED;
    sends = hello.sound === 'on';
    if (hello.size === 'client') {
      clientWindow = hello.window;
      // Disabled controls are omitted by FormData. Keep the selected fallback display.
      hello.screen = settings.screen.value;
    }
    ws.send(JSON.stringify(hello));
    sentCount = 0;
    greeted = true;
    told.problems([]);
  };
  ws.onmessage = event => {
    const data = event.data;
    if (typeof data === 'string') {
      received += /[^\x00-\x7f]/.test(data) ? utf8.encode(data).length : data.length;
      const [kind, ...values] = JSON.parse(data);
      if (Object.hasOwn(told, kind)) told[kind](...values);
      return;
    }
    received += data.byteLength;
    const piece = new Uint8Array(data), kind = piece[0];
    if (kind === PADDING) return; // already counted in received
    if (Object.hasOwn(carried, kind)) return carried[kind](data);
    if (byUdp || awaited && !begins(piece)) return;
    awaited = false;
    bytes += piece.byteLength;
    show(piece);
  };
  // Closing can take a while on a congested link, so a replaced session is silenced at once rather than in onclose.
  stop = () => {
    stop = hearing = null;
    clearTimeout(resizing);
    clearInterval(ping);
    clearInterval(report);
    path?.close();
    path = null;
    udpReady = false;
    joiner.close();
    held.clear();
    if (document.pointerLockElement === canvas) document.exitPointerLock?.();
    stopInertia();
    if (TOUCH) resetFingers();
    pointer.reset();
    // A transfer stops with the session; on the host the half-written file is removed.
    dropLanding();
    showCaption();
    offer = [];
    if (transfer) stopTransfer(stopped('the connection ended'));
    else showTransfer();
    ws.onmessage = null;
    ws.close();
    video.close();
    sound?.close();
  };
  ws.onclose = () => {
    if (ws !== socket) return;  // connect() already ended this session
    stop();
    // Retry once if the socket failed before login. A live session gets the full reconnect window.
    if (live && !leaving) retryUntil = performance.now() + RETRY;
    const retry = (!greeted && !retrying) || performance.now() < retryUntil;
    if (retry && !leaving && !refused && !undecoded) {
      $('pill-text').textContent = 'Reconnecting';
      document.body.classList.add('waiting');
      return setTimeout(() => ws === socket && !leaving && connect(true), RECONNECT);
    }
    retryUntil = 0;
    // An interrupted stream, including before its first picture, says nothing about the password.
    if (refused) try { localStorage.removeItem('password'); } catch {}
    // What the host said is wrong with it stays under the login, all of it.
    const said = [ended, ...problems].filter(Boolean).join('\n');
    const problem = undecoded ? 'This browser cannot decode the video.' : refused ? 'Could not connect. Is the password right?' :
      said || (greeted && !live && !leaving ? 'Could not connect. Check the connection and password.' : 'Disconnected');
    [problems, ended] = [[], ''];
    showProblems();
    setConnected(false, problem, !!said);
    if (document.fullscreenElement) document.exitFullscreen();
  };
}
