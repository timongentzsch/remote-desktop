// Keyboard, mouse and wheel on a computer; on a phone the fingers on the picture and the trackpad, the
// trackpad's buttons and the phone's keyboard with its key bar.

// ---- Keyboard and pointer ----

const BUTTONS = [0x110, 0x112, 0x111, 0x113, 0x114];  // DOM button index -> evdev BTN_*
const CONTROL = 29;
// KeyboardEvent.code -> evdev key code; the list is in evdev order starting at 1, "-" marks gaps.
const KEYS = { MetaLeft: 125, MetaRight: 126, ContextMenu: 127 };
('Escape Digit1 Digit2 Digit3 Digit4 Digit5 Digit6 Digit7 Digit8 Digit9 Digit0 Minus Equal Backspace Tab ' +
 'KeyQ KeyW KeyE KeyR KeyT KeyY KeyU KeyI KeyO KeyP BracketLeft BracketRight Enter ControlLeft ' +
 'KeyA KeyS KeyD KeyF KeyG KeyH KeyJ KeyK KeyL Semicolon Quote Backquote ShiftLeft Backslash ' +
 'KeyZ KeyX KeyC KeyV KeyB KeyN KeyM Comma Period Slash ShiftRight NumpadMultiply AltLeft Space CapsLock ' +
 'F1 F2 F3 F4 F5 F6 F7 F8 F9 F10 NumLock ScrollLock Numpad7 Numpad8 Numpad9 NumpadSubtract ' +
 'Numpad4 Numpad5 Numpad6 NumpadAdd Numpad1 Numpad2 Numpad3 Numpad0 NumpadDecimal - - IntlBackslash F11 F12 ' +
 '- - - - - - - NumpadEnter ControlRight NumpadDivide PrintScreen AltRight - ' +
 'Home ArrowUp PageUp ArrowLeft ArrowRight End ArrowDown PageDown Insert Delete'
).split(' ').forEach((code, i) => KEYS[code] = i + 1);

const held = new Set();  // keys and buttons that are down on the remote side
function key(code, down) {
  down ? held.add(code) : held.delete(code);
  send('key', code, +down);
}
const releaseAll = () => held.forEach(code => key(code, false));

function onKey(event) {
  const code = KEYS[event.code];
  if (!connected() || !code || event.target === $('adding')) return;
  event.preventDefault();
  if (event.repeat) return;  // the remote side generates its own repeats
  key(code, event.type === 'keydown');
  // macOS never reports keyup for keys released while Cmd is down, so let go of everything with it.
  if (event.type === 'keyup' && event.key === 'Meta') releaseAll();
}
addEventListener('keydown', onKey);
addEventListener('keyup', onKey);
addEventListener('blur', releaseAll);

// Combinations the menu sends to the machine shown, as its system has them: each key down in turn, then up the
// other way round.
const COMBOS = {
  windows: { 'Ctrl+Alt+Del': 'ControlLeft AltLeft Delete', Win: 'MetaLeft', 'Alt+Tab': 'AltLeft Tab', 'Win+L': 'MetaLeft KeyL', 'Ctrl+Shift+Esc': 'ControlLeft ShiftLeft Escape', Print: 'PrintScreen' },
  macOS: { 'Cmd+Space': 'MetaLeft Space', 'Cmd+Tab': 'MetaLeft Tab', 'Cmd+Q': 'MetaLeft KeyQ', 'Ctrl+Cmd+Q (lock)': 'ControlLeft MetaLeft KeyQ', 'Cmd+Shift+3': 'MetaLeft ShiftLeft Digit3', 'Cmd+Shift+4': 'MetaLeft ShiftLeft Digit4' },
  linux: { Super: 'MetaLeft', 'Alt+Tab': 'AltLeft Tab', 'Ctrl+Alt+T': 'ControlLeft AltLeft KeyT', 'Super+L': 'MetaLeft KeyL', Print: 'PrintScreen' },
};
function showCombos(system) {
  const combos = Object.entries(COMBOS[system] ?? {});
  $('combo').replaceChildren(new Option('Send a combination', ''), ...combos.map(([name, codes]) => new Option(name, codes)));
  $('combo').parentElement.hidden = !combos.length;
}
$('combo').onchange = () => {
  const codes = $('combo').value.split(' ').map(code => KEYS[code]);
  codes.forEach(code => key(code, true));
  codes.reverse().forEach(code => key(code, false));
  $('combo').value = '';
  $('combo').blur();
};

// A move goes over the WebSocket and, where there is one, over UDP as well, with its count: the host takes
// whichever arrives first, so a lost packet on either way holds the pointer up on neither.
function moveTo(x, y) {
  send('move', x, y, ++shown.moves);
  shown.path?.move(shown.moves, x, y);
}

// Raw updates are delivered as they happen; ordinary move events wait for the next animation frame.
canvas.addEventListener('onpointerrawupdate' in canvas ? 'pointerrawupdate' : 'pointermove', event => {
  // The picture is letterboxed inside the canvas element; map to its visible area, normalised to 0..65535.
  const scale = pictureScale(canvas.clientWidth, canvas.clientHeight);
  const normalise = (position, client, size) =>
    Math.round(Math.min(1, Math.max(0, (position - (client - size * scale) / 2) / (size * scale))) * POINTER_RANGE);
  const [x, y] = [normalise(event.clientX, canvas.clientWidth, canvas.width), normalise(event.clientY - canvas.offsetTop, canvas.clientHeight, canvas.height)];
  moveTo(x, y);
});
canvas.onmousedown = event => {
  if (forPill(event)) return showPanel(true);
  showPanel(false);  // working in the remote picture again puts the panel away
  key(BUTTONS[event.button], true);
};
addEventListener('mouseup', event => held.has(BUTTONS[event.button]) && key(BUTTONS[event.button], false));
canvas.oncontextmenu = event => event.preventDefault();
// A pinch, as a laptop's trackpad gives it to programs: scrolling with Ctrl held. The browser says one of this
// machine's trackpad in steps so small that they are sent WHEEL_PINCH times as large.
const WHEEL_PINCH = 10;
const pinchScroll = (x, y) => {
  send('key', CONTROL, 1);
  send('scroll', x, y);
  send('key', CONTROL, 0);
};
canvas.addEventListener('wheel', event => {
  event.preventDefault();
  // This machine's trackpad says a pinch as a wheel event with ctrlKey set although Ctrl is not held.
  if (event.ctrlKey && !held.has(CONTROL)) pinchScroll(Math.round(event.deltaX * WHEEL_PINCH), Math.round(-event.deltaY * WHEEL_PINCH));
  else send('scroll', Math.round(event.deltaX), Math.round(-event.deltaY));
}, { passive: false });

// ---- Fingers ----

// On a phone the window has two parts, and a gesture belongs to the part its first finger lands on.
// The picture is for looking: two fingers on it, moved apart or together, zoom it, here only. Nothing done on
// it reaches the host.
// The trackpad is the host's. One finger moves the pointer, and so the picture under it, and a tap is a click.
// Two fingers scroll, and moved apart or together they pinch. Along its bottom edge are a mouse's two buttons,
// each down for as long as a finger is on it: with one held, another finger drags.
// The browser has no part in any of it: its own zooming, panning and marking of text are off while connected
// (see `.touch.connected` in style.css), so every finger arrives here.
const TAP = 250, SLOP = 8;       // ms a tap lasts at most, and the pixels a finger may stray in it
const SPEED = 1.6, MOST_ZOOM = 16, PINCH = .12, SCROLL = 5;
const PINCH_SCROLL = 1000;       // wheel units (120 a notch) for fingers parting e-fold: 6 notches for twice as far
// The page's own controls, which no gesture begins on; of them the buttons that are a mouse's, down while a
// finger is on them; and those whose touches stay the browser's (see the end of this part).
const CONTROLS = 'button, .panel, .keybar', MOUSE_BUTTONS = '[data-button]', BROWSERS = '.panel, #keys';
const pad = $('pad'), fingers = new Map();
let touch = null;                // the gesture under way, from the first finger down to the last up
const apart = () => {
  const [a, b] = [...fingers.values()];
  return { distance: Math.max(Math.hypot(a.x - b.x, a.y - b.y), 1), x: (a.x + b.x) / 2, y: (a.y + b.y) / 2 };
};
// What a finger is on: the element under it. Chrome on Android hands a touch that lands near a button to that
// button instead (its touch adjustment), which would take the trackpad's edge around the pill away from it.
const under = ({ clientX, clientY, target }) => document.elementFromPoint(clientX, clientY) ?? target;
function fingerDown(event) {
  const on = under(event);
  if (!connected() || on.closest(CONTROLS)) return;
  event.preventDefault();  // the phone's keyboard stays up, and no mouse is made up from the touch
  showPanel(false);
  // The first finger of a touch. What is left of one whose end never came, as when the phone took it for a
  // gesture of its own, is dropped.
  if (event.isPrimary) {
    fingers.clear();
    touch = null;
  }
  fingers.set(event.pointerId, { x: event.clientX, y: event.clientY });
  if (fingers.size === 1) touch = { onPad: pad.contains(on), since: event.timeStamp, strayed: 0, most: 1 };
  else if (touch) Object.assign(touch, { most: fingers.size, two: apart(), does: null });
}
function fingerMove(event) {
  const was = fingers.get(event.pointerId), now = { x: event.clientX, y: event.clientY };
  if (!was || !touch) return;
  fingers.set(event.pointerId, now);
  if (touch.onPad && touch.most === 1) {
    touch.strayed += Math.hypot(now.x - was.x, now.y - was.y);
    if (touch.strayed < SLOP) return;
    const step = SPEED / (canvas.getBoundingClientRect().width / canvas.width);
    pointerAt = {
      x: Math.min(Math.max(pointerAt.x + (now.x - was.x) * step, 0), canvas.width - 1),
      y: Math.min(Math.max(pointerAt.y + (now.y - was.y) * step, 0), canvas.height - 1),
    };
    moveTo(Math.round(pointerAt.x / canvas.width * POINTER_RANGE), Math.round(pointerAt.y / canvas.height * POINTER_RANGE));
    place(false);  // Only the position changed. Reuse the pointer image at its current scale.
  } else if (fingers.size === 2) {
    const two = apart(), from = touch.two, spread = two.distance / from.distance;
    if (!touch.onPad) {
      zoom = Math.min(Math.max(zoom * spread, 1), MOST_ZOOM);
      place();
      touch.two = two;
      return;
    }
    touch.does ??= Math.abs(spread - 1) > PINCH ? 'pinch' : Math.hypot(two.x - from.x, two.y - from.y) > SLOP ? 'scroll' : null;
    if (touch.does === 'pinch') {
      const amount = Math.round(PINCH_SCROLL * Math.log(spread));
      if (!amount) return;  // too little yet: it adds up
      pinchScroll(0, amount);
    }
    // What is under the fingers goes where they go.
    if (touch.does === 'scroll') send('scroll', Math.round((from.x - two.x) * SCROLL), Math.round((two.y - from.y) * SCROLL));
    if (touch.does) touch.two = two;
  }
}
function fingerUp(event) {
  if (!fingers.delete(event.pointerId) || !touch) return;
  if (fingers.size === 2) touch.two = apart();  // the two that remain of more begin anew
  if (fingers.size) return;
  // A tap: one finger, down and up at once in one place. With the button held already it changes nothing.
  const tapped = touch.onPad && touch.most === 1 && touch.strayed < SLOP
    && event.type === 'pointerup' && event.timeStamp - touch.since < TAP;
  if (tapped && !held.has(BUTTONS[0])) {
    key(BUTTONS[0], true);
    key(BUTTONS[0], false);
  }
  touch = null;
}
if (TOUCH) {
  // A finger's events go to what it first touched, and from there up to the window.
  addEventListener('pointerdown', fingerDown);
  addEventListener('pointermove', fingerMove);
  addEventListener('pointerup', fingerUp);
  addEventListener('pointercancel', fingerUp);
  // Safari zooms the page at a pinch whatever a page's styles say, unless its own event for one is refused.
  addEventListener('gesturestart', event => connected() && event.preventDefault());
  // And it takes a finger held still for the start of marking text, and shows its magnifying glass, unless the
  // touch itself is refused. The events above come all the same. The browser keeps the touches it is needed
  // for: on the panel, which scrolls, and on the button that brings up the phone's keyboard, which only a tap
  // of the browser's own does. A refused touch makes no click, so the other buttons of the page, the key
  // bar's among them, are clicked here, by a finger that lifts where it came down.
  addEventListener('touchstart', event => {
    if (connected() && !under(event.changedTouches[0]).closest(BROWSERS)) event.preventDefault();
  }, { passive: false });
  addEventListener('touchend', event => {
    const button = connected() && !event.target.closest(BROWSERS) && event.target.closest(`button:not(${MOUSE_BUTTONS})`);
    const { clientX, clientY } = event.changedTouches[0];
    if (button && button.contains(document.elementFromPoint(clientX, clientY))) button.click();
  });
}
// The trackpad's buttons. Each is one finger's at a time, and a first finger takes it over from one whose end
// never came.
for (const button of pad.querySelectorAll(MOUSE_BUTTONS)) {
  const code = BUTTONS[button.dataset.button];
  let finger = null;
  const press = down => {
    button.classList.toggle('down', down);
    if (held.has(code) !== down) key(code, down);
  };
  button.onpointerdown = event => {
    event.preventDefault();  // the phone's keyboard stays up
    if (finger !== null && !event.isPrimary) return;
    finger = event.pointerId;
    button.setPointerCapture(finger);
    press(true);
  };
  button.onpointerup = button.onpointercancel = event => {
    if (event.pointerId !== finger) return;
    finger = null;
    press(false);
  };
}
pad.oncontextmenu = event => event.preventDefault();
$('fit').onclick = () => {
  zoom = 1;
  place();
};

// The phone's keyboard types into a field out of sight, and says what it wrote, not which keys: what the field
// holds is compared with what it held, and what is new goes to the host as text, which makes it appear whatever
// the keyboard's layout there (native/src/typing.rs). The field is never empty, so that a Backspace always has
// something to delete.
const BACKSPACE = 14, ENTER = 28, FILLER = '·';
const typing = $('typing'), keybar = $('keybar');
let typed = typing.value = FILLER;
// Ctrl, Alt and Super from the bar stay down until something was typed with them.
function letGo() {
  for (const sticky of keybar.querySelectorAll('[aria-pressed=true]')) {
    key(+sticky.value, false);
    sticky.ariaPressed = 'false';
  }
}
function tap(code) {
  key(code, true);
  key(code, false);
  letGo();
}
typing.oninput = event => {
  const now = typing.value;
  let same = 0;
  while (same < typed.length && typed[same] === now[same]) same++;
  for (let gone = typed.length; gone > same; gone--) tap(BACKSPACE);
  if (now.length > same) {
    send('text', now.slice(same));
    letGo();
  }
  typed = now;
  // The field begins anew between words, never while the keyboard is still composing one.
  if (!event.isComposing && (!now || now.endsWith(' '))) typed = typing.value = FILLER;
};
typing.onkeydown = event => {
  if (KEYS[event.code] || event.key !== 'Enter') return;  // a key with a code went the usual way (see onKey)
  tap(ENTER);
  typed = typing.value = FILLER;
};
function showKeys(open) {
  document.body.classList.toggle('keys', open);
  $('keys').ariaPressed = String(open);
  open ? typing.focus({ preventScroll: true }) : typing.blur();
  place();
}
$('keys').onclick = () => showKeys(!document.body.classList.contains('keys'));
typing.onblur = () => showKeys(false);  // the phone's keyboard was put away
keybar.onpointerdown = event => event.preventDefault();  // the field keeps the focus
keybar.onclick = event => {
  const button = event.target.closest('button');
  if (!button) return;
  if (!button.ariaPressed) return tap(+button.value);
  const down = button.ariaPressed !== 'true';
  button.ariaPressed = String(down);
  key(+button.value, down);
};
