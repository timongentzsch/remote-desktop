// ---- Controls and start-up ----

// Keyboard Lock, which sends system shortcuts to the remote side, only takes effect in full screen. An iPhone
// has no full screen for a page.
const enterFullscreen = () => {
  // Browsers enter full screen only at a click or a key. A page that connects by itself has had neither: the
  // first click on the picture then does it.
  if (navigator.userActivation?.isActive === false) return canvas.addEventListener('pointerdown', enterFullscreen, { once: true });
  return document.documentElement.requestFullscreen?.()?.then(() => navigator.keyboard?.lock());
};

// A dedicated socket holds permission. No password or reusable secret goes in shell history.
const agent = $('agent'), mode = $('agent-mode'), toggle = $('agent-toggle'), liveVideo = $('agent-live');
const agentTitle = agent.querySelector('summary'), agentLabel = agentTitle.textContent;
const AGENT_PING = 30000;
const endpoint = document.documentElement.dataset.mcp;
let grant;
function agentSetup() {
  const client = $('agent-client').value;
  const adapter = liveVideo.checked && client !== 'url';
  $('agent-adapter').hidden = !adapter;
  const watch = adapter && $('agent-watch').checked;
  $('agent-download').hidden = !watch;
  const host = location.hostname;
  const name = 'desktop-' + (/^[0-9.]+$/.test(host) ? host.replaceAll('.', '-') : host.split('.')[0]);
  const url = location.origin + endpoint;
  const local = `-- node "$HOME/Downloads/live-mcp.mjs" ${url}`;
  const server = watch ? local : `--url ${url}`;
  $('agent-command').textContent = {
    claude: `claude mcp add --scope user --transport ${watch ? 'stdio' : 'http'} ${name} ${watch ? local : url}`,
    codex: `codex mcp add ${name} ${server}`,
    opencode: `opencode mcp add ${name} ${server}`,
    url,
  }[client];
  $('agent-hint').textContent = client === 'url' ? 'Use this Streamable HTTP URL' : 'Run once in a terminal, then reconnect your agent';
  $('agent-copy').textContent = client === 'url' ? 'Copy URL' : 'Copy command';
}
function agentState(note) {
  const active = !!grant;
  agent.classList.toggle('active', active);
  agentTitle.textContent = active ? 'MCP active · ' + mode.selectedOptions[0].text + (liveVideo.checked ? ' · Video allowed' : '') : agentLabel;
  liveVideo.disabled = mode.disabled = settings.inert = active;
  toggle.disabled = !active && (!settings.screen.value || virtualDisplay());
  toggle.textContent = active ? 'Stop MCP' : 'Enable MCP';
  $('agent-note').textContent = note || (virtualDisplay() ? 'To share a screen, set Desktop size to Automatic or Same as host.' :
    settings.screen.value ? 'Share ' + settings.screen.value + '. Choose another under Options.' : 'Choose a screen under Options.');
}
function stopAgent() {
  grant?.close();
}
if (endpoint && /^https:\/\/[a-z0-9.-]+(:\d+)?$/i.test(location.origin)) {
  agent.hidden = false;
  agentSetup();
  $('agent-client').onchange = liveVideo.onchange = $('agent-watch').onchange = agentSetup;
  $('agent-copy').onclick = async () => {
    try {
      await navigator.clipboard.writeText($('agent-command').textContent);
      $('agent-copy').textContent = 'Copied';
    } catch {
      const range = document.createRange();
      range.selectNodeContents($('agent-command'));
      getSelection().removeAllRanges();
      getSelection().addRange(range);
      $('agent-copy').textContent = 'Selected · copy manually';
    }
  };
  toggle.onclick = () => {
    if (grant) return stopAgent();
    const ws = grant = openSocket();
    agentState('Requesting access…');
    let heartbeat, reason;
    ws.onopen = () => ws.send(JSON.stringify({mcp: mode.value, screen: settings.screen.value, live: liveVideo.checked}));
    ws.onmessage = event => {
      if (event.data === 'pong') return;
      const [kind, message] = JSON.parse(event.data);
      if (kind !== 'mcp') { reason = message; return; }
      agentState(message + ' · ' + mode.selectedOptions[0].text + '. Keep this tab open. Press Esc here to stop.' +
        (mode.value === 'control' ? ' Input from a remote viewer stops control.' : ''));
      heartbeat = setInterval(() => { if (ws.readyState === WebSocket.OPEN) ws.send('ping'); }, AGENT_PING);
    };
    ws.onclose = () => {
      clearInterval(heartbeat);
      grant = null;
      liveVideo.checked = $('agent-watch').checked = false;
      agentSetup();
      agentState(reason || 'MCP stopped.');
    };
  };
  addEventListener('pagehide', stopAgent);
  addEventListener('keydown', event => {
    if (grant && event.key === 'Escape') {
      event.preventDefault();
      stopAgent();
    }
  });
}

// Screen enumeration uses the same authentication as streaming, without waking or resizing the host.
const displayNotes = {
  windows: 'Windows may resize the selected display and change its scale. People at the host can see your activity.',
  x11: 'X11 can resize a single unrotated display. People at the host can see your activity.',
  mirror: 'The Mac mirrors the virtual desktop on its displays. People at the Mac can see your activity.',
  virtual: 'Supported Wayland desktops try to turn off local displays while using a virtual screen. Privacy is not guaranteed.',
};
let displayKind, displayFallback = false, discovery, missingScreen = false, displayWarning = '';
const virtualDisplay = () => settings.size.value === 'client' && !displayFallback && ['virtual', 'mirror'].includes(displayKind);
function showDisplay() {
  const client = settings.size.value === 'client';
  let shared = 'People at the host can see this screen.';
  if (TOUCH) {
    const { size, display } = videoSize();
    shared += size === 'host' ? ' Full host resolution.' : ` Video adapts up to ${display} px on the long edge.`;
  }
  displayWarning = [displayFallback && 'Could not fit the desktop to your window. Showing a host display.', missingScreen && !virtualDisplay() &&
    'Selected screen unavailable. Using the first available screen.'].filter(Boolean).join(' ');
  const message = client && !displayFallback ?
    displayNotes[displayKind] ?? 'This may change or turn off the host’s displays. Do not assume privacy.' : shared;
  $('display-info').textContent = connected() || !displayWarning ? message : displayWarning + ' ' + message;
  if (displayWarning && !connected()) $('options').open = true;
  showProblems();
  $('screens').hidden = virtualDisplay() || connected() && !settings.screen.value;
  settings.screen.disabled = virtualDisplay();
  pointer.describe();
  if (!agent.hidden && !grant) agentState();
}
function listScreens(names, shown) {
  missingScreen ||= !!settings.screen.value && !names.includes(settings.screen.value);
  settings.screen.replaceChildren(...names.map(name => new Option(name)));
  settings.screen.value = shown;
  $('list-screens').textContent = 'Refresh';
  showDisplay();
}
function discover() {
  if (!login.reportValidity() || discovery) return;
  const button = $('list-screens'), query = discovery = openSocket();
  button.disabled = true;
  $('summary').textContent = '';
  query.onopen = () => query.send(JSON.stringify({ listScreens: true, password: login.password.value, screen: settings.screen.value }));
  let answered = false;
  query.onmessage = event => {
    if (query !== discovery) return;
    const [kind, mode, list, shared] = JSON.parse(event.data);
    if (kind !== 'displays') return;
    answered = true;
    displayKind = mode;
    pointer.describe(shared);
    if (list) listScreens(...list);
    else {
      showDisplay();
      $('summary').textContent = 'No screens listed. You can still try Connect.';
    }
  };
  query.onclose = () => {
    if (query !== discovery) return;
    discovery = null;
    button.disabled = false;
    if (!answered) $('summary').textContent = 'Could not list screens. Check your connection and password.';
  };
}
$('list-screens').onclick = discover;
login.onsubmit = event => {
  event.preventDefault();
  stopAgent();
  discovery?.close();
  discovery = null;
  $('list-screens').disabled = false;
  if (login.fullscreen.checked) enterFullscreen();
  setConnecting(true);
  $('summary').textContent = '';
  connect();
};
settings.onsubmit = event => event.preventDefault();
// What the choice between response and quality means, in words, and where the menu stands and whether it stays.
const MODE_SAYS = {
  25: 'Quickest reaction. The picture softens when the connection is busy. Best for games.',
  100: 'Quick reaction, and text sharpens as soon as the screen is still.',
  400: 'Full detail, always. Motion may lag on a slow connection.',
};
function showChoices() {
  showDisplay();
  $('patience-says').textContent = MODE_SAYS[settings.patience.value];
  document.body.dataset.pin = settings.pin?.value ?? 'bottom';
  const numbers = settings.numbers.value;
  document.body.classList.toggle('pinned', numbers === 'always');
  document.body.classList.toggle('detailed', numbers === 'detailed');
  if (numbers !== 'detailed') $('hud').hidden = true;
}
settings.onchange = event => {
  if (event.target === settings.screen) missingScreen = false;
  try {
    localStorage[SETTINGS_KEY] = JSON.stringify(Object.fromEntries(SAVED.map(name => [name, settings[name].value])));
  } catch {}
  const { name } = event.target;
  showChoices();
  if (name === 'bitrate' || name === 'patience') send(name, +settings[name].value);  // take effect in the running stream
  else if (name === 'screen' && connected() && !virtualDisplay()) send('screen', settings.screen.value); // live zero-reconnect switch
  else if (name === 'sound') hearing?.(settings.sound.value === 'on');
  if (RESTARTS.includes(name) && connected()) connect();
};
$('pill').onclick = () => showPanel(settings.hidden);
$('leave').onclick = () => {
  leaving = true;
  retryUntil = 0;
  socket.close();
  setConnected(false, 'Disconnected');  // also when no session is up, between tries
};
$('fullscreen').onclick = () => document.fullscreenElement ? document.exitFullscreen() : enterFullscreen();

try {
  const stored = localStorage[SETTINGS_KEY];
  const saved = JSON.parse(stored ?? localStorage.settings);
  // Earlier phone sessions saved a forced Host size even when only the sound changed.
  if (TOUCH && !stored) delete saved.size;
  // What earlier versions had: five steps for three modes, and two boxes for the numbers.
  saved.patience = { 50: 25, 200: 400 }[saved.patience] ?? saved.patience;
  saved.numbers ??= localStorage.hud === 'true' ? 'detailed' : localStorage.shown === 'true' ? 'always' : 'near';
  if (saved.screen) settings.screen.add(new Option(saved.screen));
  for (const name of SAVED) {
    if (saved[name] !== undefined) settings[name].value = saved[name];
    if (settings[name].selectedIndex < 0) settings[name].selectedIndex = 0;  // a saved choice that no longer exists
  }
} catch {}
if (!document.documentElement.requestFullscreen) login.fullscreen.closest('label').hidden = $('fullscreen').hidden = true;
showChoices();
try { login.password.value = localStorage.password ?? ''; } catch {}
// Each box keeps what it was set to, and is as the page marks it until it is set.
for (const box of [login.fullscreen, login.auto]) {
  try { box.checked = (localStorage[box.name] ?? String(box.defaultChecked)) === 'true'; } catch {}
  box.onchange = () => { try { localStorage[box.name] = box.checked; } catch {} };
}
login.password.required = !document.documentElement.classList.contains('open');
$('host').textContent = location.hostname.replace(/\.local$/, '') || 'Remote Desktop';
setConnected(false);
// The host writes a newer version it knows of into the page (server.rs), so that it shows before the login.
if (document.documentElement.dataset.newer) showNewer(document.documentElement.dataset.newer, document.documentElement.dataset.automatic === 'true');
// Asked to connect as soon as the page opens: as if Connect were pressed, where the password is there.
if (login.auto.checked && login.checkValidity()) login.requestSubmit();
else if (!login.password.required) discover();
