// The pill, the menu it opens, and the login's state: what they show of a session and its connection.

// The pill slides in while the pointer is at its place on the window's edge (or on the pill itself), and for
// PEEK ms after connecting so that it is known to be there.
const EDGE = 16, PEEK = 3000;
let atEdge = false, peeking = 0;
const showPill = () => document.body.classList.toggle('pill-shown', atEdge || !!peeking);
addEventListener('pointermove', event => {
  if (event.buttons) return;  // a drag in the remote picture is not a request for the pill
  const box = $('pill').getBoundingClientRect();  // all but a line of it beyond the window's edge while hidden
  const near = document.body.dataset.pin.startsWith('top') ? event.clientY < Math.max(box.bottom, 0) + EDGE : event.clientY > Math.min(box.top, innerHeight) - EDGE;
  atEdge = event.clientX > box.left - EDGE && event.clientX < box.right + EDGE && near;
  showPill();
});
document.documentElement.addEventListener('pointerleave', () => showPill(atEdge = false));
function peek(ms) {
  clearTimeout(peeking);
  peeking = setTimeout(() => showPill(peeking = 0), ms);
  showPill();
}
// A press where the pill stands when shown, or between there and the edge, while it is away or on its way, is
// the pill's: it opens the menu, and the remote side is sent nothing of it.
function forPill({ clientX: x, clientY: y }) {
  const pill = $('pill'), overlay = pill.parentElement.getBoundingClientRect();
  const [left, top] = [overlay.left + pill.offsetLeft, overlay.top + pill.offsetTop];  // without its translate
  const inside = document.body.dataset.pin.startsWith('top') ? y <= top + pill.offsetHeight : y >= top;
  return Math.abs(pill.getBoundingClientRect().top - top) > 1 && inside && x >= left && x <= left + pill.offsetWidth;
}

// While the session shown is taken up again, for how long that has been tried, with a way to stop.
let retrying;
function showRetrying(since) {
  clearInterval(retrying);
  const say = () => document.body.classList.contains('waiting')
    ? $('retrying').textContent = `Trying for ${Math.round((performance.now() - since) / 1000)} s`
    : clearInterval(retrying);
  say();
  retrying = setInterval(say, 1000);
}

function showPanel(open) {
  settings.hidden = !open;
  document.body.classList.toggle('panel-open', open);
}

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
      if (document.body.classList.contains('picks')) settings.prepend($('picker'));
      $('pill').before(settings);
      showPanel(false);
    }
    peek(PEEK);
  } else {
    document.body.classList.remove('slow', 'waiting');
    showPanel(false);
    login.after(settings);
    login.querySelector('.host').append($('picker'));
    settings.hidden = false;
  }
  $('summary').textContent = problem;
  $('summary').classList.toggle('problem', !!problem);
  $('summary').classList.toggle('warning', warning);
  showMachines();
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
let colourDetail = 'full';  // as the stream's latest decoder configuration says
function showStatistics(frames, parts, received, allowed, heldBack, way) {
  const delay = Math.round(Object.values(parts).reduce((sum, part) => sum + part));
  const slow = heldBack && allowed < SLOW_RATE;
  const megabits = kbps => (kbps / 1000).toFixed(1);
  // No frame in the last second: the host sends none while its screen stays as it is.
  const rate = frames ? `${frames} fps` : 'still';
  document.body.classList.toggle('slow', slow);
  $('now-fps').textContent = rate;
  $('now-delay').textContent = `${delay} ms`;
  $('now-bitrate').textContent = `${megabits(received)} Mbit/s`;
  [$('now-size').textContent, $('now-way').textContent] = [`${canvas.width} × ${canvas.height}`, way];
  const { clientWindow, sourceSize, windowsScale } = shown, [width, height, ratio] = clientWindow ?? [];
  const requested = clientWindow &&
    (Math.abs(sourceSize.width - width * ratio) > 1 || Math.abs(sourceSize.height - height * ratio) > 1)
    ? ` (browser requested ${Math.round(width * ratio)} × ${Math.round(height * ratio)})` : '';
  const percent = Math.round(ratio * 100);
  const scale = Number.isFinite(windowsScale) ? `, Windows scale ${windowsScale}%${windowsScale !== percent ? ` (${percent}% requested)` : ''}` : '';
  $('now-picture').textContent =
    `${canvas.width} × ${canvas.height}${requested}${scale}, ${colourDetail} colour detail, ${way}, up to ${megabits(allowed)} Mbit/s`;
  $('notice').textContent = `This connection carries about ${megabits(allowed)} Mbit/s. Moving pictures are softened so the session stays responsive.`;
  // A phone's pill is short enough to leave the trackpad's buttons beside it free; in the trackpad's column it
  // says only what the menu below it does not: no way, a state without its numbers, a transfer alone.
  const side = document.body.classList.contains('side');
  const numbers = [rate, `${delay} ms`, ...(TOUCH ? [] : [`${megabits(received)} Mbit/s`]), ...(side ? [] : [way])];
  const said = shown.problems.length ? ['View only', ...(side ? [] : TOUCH ? numbers.slice(0, 1) : numbers)] : numbers;
  const transferring = transferWords();
  $('pill-text').textContent = slow ? `Slow link${side ? '' : ` / ${megabits(allowed)} Mbit/s`}` : (side && transferring ? [transferring] : [...said, transferring].filter(Boolean)).join(' / ');
  showTransfer();
  for (const [name, value] of Object.entries(parts)) {
    settings.querySelector(`.bar .${name}`).style.setProperty('--weight', Math.max(value, 0.5));
    settings.querySelector(`output.${name}`).textContent = value.toFixed(value < 10 ? 1 : 0);
  }
}
