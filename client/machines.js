// The window's machines: what this browser keeps of each, the list the name opens, switching and adding.

// The window holds a session with each of the owner's machines that run a host, as this one lists them (only
// to the owner's devices, server.rs), and with those added here by name or address: another's machine that
// lets you in with its password. One is shown at a time, and only it streams (see `me.hide`). Where the list
// is empty, the page is this machine's alone.
const OPEN = document.documentElement.classList.contains('open');  // this host lets this device in as it is
const OLDEST = '0.16.0';  // the first version that takes sessions from another machine's page
const padded = version => version.split('.').map(part => part.padStart(6, '0')).join('.');
const tooOld = machine => !machine.here && !!machine.version && padded(machine.version) < padded(OLDEST);
const asks = machine => machine.added || !OPEN;  // whether it wants a password
let machines = [shown.machine];

// What this browser keeps of each machine, by its host: its settings, whether the numbers are always shown, its
// password, when a session with it last began (`used`), where it was added here its name and address, and where
// this host listed it its name and system (`listed`), so that it is listed as offline while it is not.
let kept = {};
try { kept = JSON.parse(localStorage.machines ?? '{}'); } catch {}
const keep = () => { try { localStorage.machines = JSON.stringify(kept); } catch {} };
const keptOf = machine => kept[new URL(machine.address).host] ??= {};

// Puts the shown machine's settings, as kept, into the panel, and its password into the login.
function loadSettings() {
  const { settings: saved = {}, shown: always = false, password = '' } = keptOf(shown.machine);
  settings.reset();
  showScreens(...shown.screens ?? [saved.screen ? [saved.screen] : [], saved.screen]);  // listed once connected
  for (const name of SAVED) {
    if (name in saved) settings[name].value = saved[name];
    if (settings[name].selectedIndex < 0) settings[name].selectedIndex = 0;  // a saved choice that no longer exists
  }
  settings.shown.checked = always;
  // A phone is shown the host's screen as it is, which it zooms into itself, with the pointer drawn here, and
  // its menu stays above the trackpad.
  if (TOUCH) for (const [name, value] of [['size', 'host'], ['cursor', 'no'], ['pin', 'bottom'], ['shown']]) {
    if (value) settings[name].value = value;
    settings[name].closest('label').hidden = true;
  }
  login.password.value = password;
  showCombos($('system').textContent);
  showChoices();
}
// The host's screens and the one it shows. The choice is only offered where there is one to make.
function showScreens(names, showing) {
  settings.screen.replaceChildren(...names.map(name => new Option(name)));
  settings.screen.value = showing;
  settings.screen.parentElement.hidden = names.length < 2;
}

// The list: each machine's name, its system, and its mark, and at the right whether somebody else is connected
// to it; one too old says so instead and is not offered, nor is one offline.
function showMachines() {
  const buttons = machines.map(machine => {
    const button = document.createElement('button'), old = tooOld(machine);
    button.type = 'button';
    button.innerHTML = '<span class="mark" aria-hidden="true"></span><span></span><small></small><small class="state"></small>';
    button.children[1].textContent = machine.name;
    button.children[2].textContent = old ? 'update this machine' : machine.system ?? '';
    button.children[3].textContent = machine.offline ? 'offline' : machine.viewers && !machine.here ? 'in use' : '';  // here: you are on it
    button.classList.toggle('live', !!machine.session?.live);
    button.classList.toggle('asks', asks(machine) && !keptOf(machine).password);
    button.classList.toggle('offline', !!machine.offline);
    button.ariaCurrent = String(machine === shown.machine);
    button.disabled = old || !!machine.offline;
    button.onclick = () => { pick(false); showMachine(machine); };
    if (!machine.added) return button;
    // One added here has a × beside it, which takes it off the list and forgets it.
    const row = document.createElement('div'), remove = document.createElement('button');
    row.className = 'row';
    [remove.type, remove.className, remove.textContent, remove.ariaLabel] = ['button', 'remove', '×', `Remove ${machine.name}`];
    remove.onclick = () => forget(machine);
    row.append(button, remove);
    return row;
  });
  $('machines').replaceChildren(...buttons, $('add'), $('adding'));
}

function forget(machine) {
  if (machine === shown.machine) showMachine(machines[0]);
  if (machine.session) {
    machine.session.leaving = true;
    machine.session.stop?.();
  }
  delete kept[new URL(machine.address).host];
  keep();
  machines = machines.filter(known => known !== machine);
  showMachines();
}

// Shows a machine: its session where it goes on, else its login, which connects by itself only with "Connect on
// open", as when the page opens, and where nothing need be typed. The machine left keeps its session for a while,
// hidden.
function showMachine(machine) {
  if (machine === shown.machine) return;
  releaseAll();
  if (shown.live) shown.hide();
  else {
    shown.leaving = true;
    shown.stop?.();
  }
  shown = machine.session ?? newSession(machine);
  $('system').textContent = machine.system ?? '';
  [pointerAt, zoom] = [null, 1];
  context.fillRect(0, 0, canvas.width, canvas.height);
  document.documentElement.classList.toggle('open', !asks(machine));
  login.password.required = asks(machine);
  $('host').textContent = machine.name;
  loadSettings();
  document.body.classList.remove('waiting');
  document.body.classList.toggle('remote-cursor', settings.cursor.value === 'yes');
  showProblems();
  showTransfer();
  if (TOUCH) showPanel(false);
  if (shown.live) {
    shown.resume();
    setConnected(true);
    resizeWindow();
    if (!TOUCH) offerClipboard();
  } else {
    setConnected(false);
    if (!login.auto.checked) return;
    if (asks(machine) && !login.password.value) return login.password.focus();
    setConnecting(true);
    connect();
  }
  place();
}

// The name opens and closes the list, where there are other machines.
function pick(open) {
  $('machines').hidden = !open;
  $('pick').ariaExpanded = String(open);
}
$('pick').onclick = () => document.body.classList.contains('picks') && pick($('machines').hidden);
addEventListener('pointerdown', event => $('picker').contains(event.target) || pick(false));
$('picker').onkeydown = event => event.key === 'Escape' && !$('machines').hidden && (pick(false), $('pick').focus());

// "+" takes a machine's name or address, and shows it.
$('add').onclick = () => {
  [$('add').hidden, $('adding').hidden] = [true, false];
  $('adding').focus();
};
$('adding').onblur = () => {
  [$('add').hidden, $('adding').hidden, $('adding').value] = [false, true, ''];
};
$('adding').onkeydown = event => {
  if (event.key === 'Escape') $('adding').blur();
  if (event.key !== 'Enter') return;
  event.preventDefault();
  let address;
  try { address = new URL(/^https?:\/\//.test($('adding').value) ? $('adding').value : `https://${$('adding').value.trim()}`); }
  catch { return; }
  $('adding').blur();
  pick(false);
  let machine = machines.find(known => new URL(known.address).host === address.host);
  if (!machine) {
    machine = { name: address.hostname.split('.')[0], address: address.origin, added: true };
    Object.assign(keptOf(machine), { name: machine.name, address: machine.address });
    keep();
    machines.push(machine);
  }
  showMachine(machine);
};
