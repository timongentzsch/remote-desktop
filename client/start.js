// The page's controls and its start-up: it runs last, once every other script has defined what it uses.

// The machines this host lists, and those added here, in the list the name opens.
fetch('/machines').then(answer => answer.json()).then(listed => {
  if (!listed.length) return;
  const here = listed.find(machine => machine.here) ?? {};
  Object.assign(shown.machine, here, { address: shown.machine.address });  // reached as the page is
  const hosts = new Set([location.host, ...listed.map(machine => new URL(machine.address).host)]);
  const added = Object.entries(kept).filter(([host, { address }]) => address && !hosts.has(host))
    .map(([, { name, address }]) => ({ name, address, added: true }));
  machines = [shown.machine, ...listed.filter(machine => !machine.here), ...added];
  document.body.classList.add('picks');
  [$('host').textContent, $('system').textContent] = [shown.machine.name, shown.machine.system ?? ''];
  if (connected()) settings.prepend($('picker'));
  showMachines();
  place();
}).catch(() => {});

// Keyboard Lock, which sends system shortcuts to the remote side, only takes effect in full screen. An iPhone
// has no full screen for a page.
const enterFullscreen = () => {
  // Browsers enter full screen only at a click or a key. A page that connects by itself has had neither: the
  // first click on the picture then does it.
  if (navigator.userActivation?.isActive === false) return canvas.addEventListener('pointerdown', enterFullscreen, { once: true });
  return document.documentElement.requestFullscreen?.()?.then(() => navigator.keyboard?.lock());
};

login.onsubmit = event => {
  event.preventDefault();
  if (login.fullscreen.checked) enterFullscreen();
  setConnecting(true);
  $('summary').textContent = '';
  connect();
};
$('more').onclick = () => $('more').ariaExpanded = String($('more').ariaExpanded !== 'true');
settings.onsubmit = event => event.preventDefault();
// What the choice between response and quality means, in words, and where the menu stands and whether it stays.
function showChoices() {
  const chosen = settings.querySelector('[name=patience]:checked');
  $('patience-says').textContent = `${chosen.ariaLabel}: video may run ${chosen.value} ms behind.`;
  document.body.dataset.pin = settings.pin.value;
  document.body.classList.toggle('pinned', settings.shown.checked);
}
settings.onchange = event => {
  if (event.target === $('adding')) return;  // during a session the list is in the menu
  Object.assign(keptOf(shown.machine), {
    settings: Object.fromEntries(SAVED.map(name => [name, settings[name].value])), shown: settings.shown.checked,
  });
  keep();
  const { name } = event.target;
  showChoices();
  if (name === 'bitrate' || name === 'patience') send(name, +settings[name].value);  // take effect in the running stream
  else if (name !== 'pin' && name !== 'shown' && connected()) connect();              // the others when the capture starts
};
$('pill').onclick = () => showPanel(settings.hidden);
$('leave').onclick = () => {
  shown.leaving = true;
  shown.stop?.();  // silenced at once, as a replaced session is (see `end`), not once the socket has closed
  setConnected(false, 'Disconnected');  // also when no session is up, between tries
};
$('fullscreen').onclick = () => document.fullscreenElement ? document.exitFullscreen() : enterFullscreen();

loadSettings();
if (!document.documentElement.requestFullscreen) login.fullscreen.closest('label').hidden = $('fullscreen').hidden = true;
// Each box keeps what it was set to, and is as the page marks it until it is set.
for (const box of [login.fullscreen, login.auto]) {
  try { box.checked = (localStorage[box.name] ?? String(box.defaultChecked)) === 'true'; } catch {}
  box.onchange = () => { try { localStorage[box.name] = box.checked; } catch {} };
}
login.password.required = !OPEN;
setConnected(false);
// The host writes a newer version it knows of into the page (server.rs), so that it shows before the login.
if (document.documentElement.dataset.newer) showNewer(document.documentElement.dataset.newer, document.documentElement.dataset.automatic === 'true');
// Asked to connect as soon as the page opens: as if Connect were pressed, where the password is there.
if (login.auto.checked && login.checkValidity()) login.requestSubmit();
