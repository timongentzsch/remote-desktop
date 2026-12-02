// The page's controls and its start-up: it runs last, once every other script has defined what it uses.

// The machines this host lists, those added here, and those it listed before but not now, in the list the name
// opens, the one used last first after this one. How many are connected to this machine is said by its page,
// which it served before this page connected.
fetch('/machines').then(answer => answer.json()).then(listed => {
  if (!listed.length) return;
  const here = listed.find(machine => machine.here) ?? {};
  Object.assign(shown.machine, here, { address: shown.machine.address, viewers: +(document.documentElement.dataset.viewers ?? 0) });  // reached as the page is
  const others = listed.filter(machine => !machine.here);
  for (const { name, address, system } of others) keptOf({ address }).listed = { name, system };
  keep();
  const hosts = new Set([location.host, ...listed.map(machine => new URL(machine.address).host)]);
  const absent = Object.entries(kept).filter(([host]) => !hosts.has(host));
  const added = absent.filter(([, { address, listed: before }]) => address && !before)
    .map(([, { name, address }]) => ({ name, address, added: true }));
  const offline = absent.filter(([, { listed: before }]) => before)
    .map(([host, { listed: before }]) => ({ ...before, address: `https://${host}`, offline: true }));
  const rest = [...others, ...added, ...offline], used = machine => keptOf(machine).used ?? 0, last = Math.max(...rest.map(used));
  rest.sort((a, b) => (used(b) === last) - (used(a) === last));
  machines = [shown.machine, ...rest];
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
  if (event.target === $('adding') || event.target === $('combo')) return;  // the list's field (in the menu during a session) and the keys are no settings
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
$('give-up').onclick = () => $('leave').click();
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
