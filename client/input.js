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
).split(' ').forEach((code, i) => { if (code !== '-') KEYS[code] = i + 1; });

const held = new Set();  // keys and buttons that are down on the remote side
// Someone is waiting for what their input does. Moving the pointer alone does not count.
const HANDS_ON = 1000;
let inputAt = -Infinity;
const handsOn = () => held.size > 0 || performance.now() - inputAt < HANDS_ON;
function noteInput() {
  inputAt = performance.now();
}
function key(code, down) {
  const button = BUTTONS.includes(code);
  // Allow a delayed picture after release, but never anchor the next drag to it.
  if (TOUCH && button && down && !buttonHeld()) {
    if (drag.size) finishDrag();
    if (touch) touch.immediate = undefined;
  }
  if (down) held.add(code);
  else held.delete(code);
  noteInput();
  if (button) {
    if (TOUCH && down) {
      if (touch) touch.button = true;
      if (!positioned && pointer.local) touchPosition();
    }
    moveKind = moveKind === 0xff ? FIRST_MOVE : moveKind + 1;
    if (typeof lastMoveX === 'number' && lastMoveX >= 0 && lastMoveY >= 0) send('move', lastMoveX, lastMoveY, moves);
  }
  if (udpReady && canSend()) path?.tell(KEY_KIND, sentCount + 1, code << 16 | down, moves, lastMoveX << 16 | lastMoveY & 0xFFFF);
  send('key', code, +down);
}
const releaseAll = () => held.forEach(code => key(code, false));

function onKey(event) {
  if (connected() && event.type === 'keydown' && event.ctrlKey && event.altKey && event.code === 'KeyS') {
    event.preventDefault();
    settings.numbers.value = settings.numbers.value === 'detailed' ? 'near' : 'detailed';
    settings.numbers.dispatchEvent(new Event('change', { bubbles: true }));
    return;
  }
  if (connected() && event.type === 'keydown' && event.ctrlKey && event.altKey && /^Digit[1-9]$/.test(event.code)) {
    const idx = Number(event.code.slice(5)) - 1;
    const opt = settings.screen?.options?.[idx];
    if (opt && !virtualDisplay()) {
      event.preventDefault();
      settings.screen.value = opt.value;
      send('screen', opt.value);
      return;
    }
  }
  const code = KEYS[event.code];
  if (!connected() || !code) return;
  event.preventDefault();
  if (event.repeat) return;  // the remote side generates its own repeats
  key(code, event.type === 'keydown');
  // macOS never reports keyup for keys released while Cmd is down, so let go of everything with it.
  if (event.type === 'keyup' && event.key === 'Meta') releaseAll();
}
addEventListener('keydown', onKey);
addEventListener('keyup', onKey);
addEventListener('blur', releaseAll);

// Send moves over UDP immediately; dedup unchanged coordinates and only send a slow TCP keepalive when UDP is healthy.
let lastMoveX = -1, lastMoveY = -1, lastTcpMove = 0;
function moveTo(x, y, forceTcp = false) {
  if (!forceTcp && x === lastMoveX && y === lastMoveY) return;
  lastMoveX = x; lastMoveY = y;
  const now = performance.now();
  moves++;
  path?.tell(moveKind, moves, x << 16 | y);
  if (forceTcp || !udpReady || !path || now - lastTcpMove >= 120) {
    lastTcpMove = now;
    send('move', x, y, moves);
  }
}
function sendScroll(h, v) {
  if (!h && !v) return;
  noteInput();
  if (udpReady && path) path.tell(SCROLL_KIND, h, v);
  else send('scroll', h, v);
}
function sendRel(dx, dy) {
  if (!dx && !dy) return;
  noteInput();
  if (udpReady && path) path.tell(REL_KIND, dx, dy);
  else send('rel', dx, dy);
}

// Keep desktop drags on the canvas when crossing the controls. Mouse events below handle chords.
if (!TOUCH) {
  canvas.onpointerdown = event => canvas.setPointerCapture(event.pointerId);
  canvas.onpointercancel = () => {
    for (const button of BUTTONS) if (held.has(button)) key(button, false);
  };
}
// Raw updates are delivered as they happen; ordinary move events wait for the next animation frame.
canvas.addEventListener('onpointerrawupdate' in canvas ? 'pointerrawupdate' : 'pointermove', mousePosition);
function mousePosition(event, forceTcp = false) {
  if (document.pointerLockElement === canvas) {
    sendRel(Math.round(event.movementX || 0), Math.round(event.movementY || 0));
    return;
  }
  // The picture is letterboxed inside the canvas element; map to its visible area, normalised to 0..65535.
  const cw = canvas.clientWidth, ch = canvas.clientHeight, w = canvas.width, h = canvas.height;
  if (!w || !h) return;
  const scale = Math.min(cw / w, ch / h), sw = w * scale, sh = h * scale;
  const x = Math.round(clamp((event.clientX - (cw - sw) / 2) / sw, 0, 1) * POINTER_RANGE);
  const y = Math.round(clamp((event.clientY - (ch - sh) / 2) / sh, 0, 1) * POINTER_RANGE);
  moveTo(x, y, forceTcp);
}
canvas.onmousedown = event => {
  mousePosition(event, true);  // a first click can arrive without a move after connecting
  showPanel(false);  // working in the remote picture again puts the panel away
  key(BUTTONS[event.button], true);
};
addEventListener('mouseup', event => held.has(BUTTONS[event.button]) && key(BUTTONS[event.button], false));
canvas.oncontextmenu = event => event.preventDefault();
// A pinch, as a laptop's trackpad gives it to programs: scrolling with Ctrl held. The browser says one of this
// machine's trackpad in steps so small that they are sent WHEEL_PINCH times as large.
const WHEEL_PINCH = 10;
const pinchScroll = (x, y) => {
  noteInput();
  send('key', CONTROL, 1);
  send('scroll', x, y);
  send('key', CONTROL, 0);
};
let wheelRemX = 0, wheelRemY = 0;
canvas.addEventListener('wheel', event => {
  event.preventDefault();
  const unit = event.deltaMode === 1 ? 40 : event.deltaMode === 2 ? 400 : 1;
  // This machine's trackpad says a pinch as a wheel event with ctrlKey set although Ctrl is not held.
  if (event.ctrlKey && !held.has(CONTROL)) {
    pinchScroll(Math.round(event.deltaX * unit * WHEEL_PINCH), Math.round(-event.deltaY * unit * WHEEL_PINCH));
    return;
  }
  wheelRemX += event.deltaX * unit;
  wheelRemY += -event.deltaY * unit;
  const sx = Math.trunc(wheelRemX), sy = Math.trunc(wheelRemY);
  wheelRemX -= sx;
  wheelRemY -= sy;
  sendScroll(sx, sy);
}, { passive: false });
const lockBtn = $('lock-pointer');
if (lockBtn) {
  if (TOUCH || !canvas.requestPointerLock) lockBtn.closest('label').hidden = true;
  else {
    lockBtn.onclick = () => document.pointerLockElement === canvas ? document.exitPointerLock?.() : canvas.requestPointerLock?.();
    document.addEventListener('pointerlockchange', () => { lockBtn.textContent = document.pointerLockElement === canvas ? 'Release' : 'Capture'; });
  }
}

// Gamepad passthrough: poll standard Xbox-layout controllers only while one is connected and state changes.
// A lost datagram must not leave a button held: the state is told again after so many ms.
const PAD_REPEAT = 100;
let padRaf = 0, lastPadKey = '', padTold = 0;
function pollGamepad() {
  padRaf = 0;
  if (!connected() || typeof navigator.getGamepads !== 'function') return;
  const pad = [...(navigator.getGamepads() || [])].find(Boolean);
  if (!pad) return;
  let buttons = 0;
  for (let i = 0; i < Math.min(16, pad.buttons.length); i++) {
    if (i === 6 || i === 7) continue; // triggers sent as analog bytes
    const bit = i < 6 ? i : i - 2;
    if (pad.buttons[i]?.pressed) buttons |= (1 << bit);
  }
  const toI8 = v => Math.max(-127, Math.min(127, Math.round((Math.abs(v || 0) < 0.05 ? 0 : v) * 127)));
  const axes = [toI8(pad.axes[0]), toI8(pad.axes[1]), toI8(pad.axes[2]), toI8(pad.axes[3])];
  const triggers = [Math.round((pad.buttons[6]?.value || 0) * 255), Math.round((pad.buttons[7]?.value || 0) * 255)];
  const keyStr = `${buttons}:${axes.join(',')}:${triggers.join(',')}`;
  const changed = keyStr !== lastPadKey, byUdp = udpReady && path, now = performance.now();
  if (changed || byUdp && now - padTold >= PAD_REPEAT) {
    [lastPadKey, padTold] = [keyStr, now];
    if (changed) noteInput();
    if (byUdp) {
      const [lx, ly, rx, ry, lt, rt] = [...axes, ...triggers].map(value => value & 0xFF);
      path.tell(GAMEPAD_KIND, buttons << 16 | lx << 8 | ly, rx << 24 | ry << 16 | lt << 8 | rt);
    }
    else send('gamepad', buttons, ...axes, ...triggers);
  }
  padRaf = requestAnimationFrame(pollGamepad);
}
addEventListener('gamepadconnected', () => { if (!padRaf) padRaf = requestAnimationFrame(pollGamepad); });
addEventListener('gamepaddisconnected', () => { lastPadKey = ''; });

// ---- Fingers ----

// On a phone the window has two parts, and a gesture belongs to the part its first finger lands on.
// The picture is for looking: two fingers on it, moved apart or together, zoom it, here only. Nothing done on
// it reaches the host.
// The trackpad is the host's. One finger moves the pointer, and so the picture under it, and a tap is a click.
// Two fingers scroll, and moved apart or together they pinch. Along its bottom edge are a mouse's two buttons,
// each down for as long as a finger is on it: with one held, another finger drags.
// The browser has no part in any of it: its own zooming, panning and marking of text are off while connected
// (see `.touch.connected` in the styles), so every finger arrives here.
const TAP = 250, SLOP = 8;       // ms a tap lasts at most, and the pixels a finger may stray in it
const SPEED = 1.6, MOST_ZOOM = 16, PINCH = .12, SCROLL = 5;
const PINCH_SCROLL = 1000;       // wheel units (120 a notch) for fingers parting e-fold: 6 notches for twice as far
// The page's own controls, which no gesture begins on; of them the buttons that are a mouse's, down while a
// finger is on them; and those whose touches stay the browser's (see the end of this part).
const CONTROLS = 'button, .panel, .keybar', MOUSE_BUTTONS = '[data-button]', BROWSERS = '.panel, #keys';
const pad = $('pad'), fingers = new Map();
let touch = null;                // the gesture under way, from the first finger down to the last up
const apart = () => {
  const it = fingers.values(), a = it.next().value, b = it.next().value;
  return { distance: Math.max(Math.hypot(a.x - b.x, a.y - b.y), 1), x: (a.x + b.x) / 2, y: (a.y + b.y) / 2 };
};
// What a finger is on: the element under it. Chrome on Android hands a touch that lands near a button to that
// button instead (its touch adjustment), which would take the trackpad's edge around the pill away from it.
const under = ({ clientX, clientY, target }) => document.elementFromPoint(clientX, clientY) ?? target;
let scrollVx = 0, scrollVy = 0, inertiaRaf = 0, lastScrollAt = 0;
function stopInertia() {
  if (inertiaRaf) cancelAnimationFrame(inertiaRaf);
  inertiaRaf = 0;
  scrollVx = scrollVy = 0;
}
function startInertia() {
  if (Math.hypot(scrollVx, scrollVy) < 1) return;
  const tick = () => {
    scrollVx *= 0.92;
    scrollVy *= 0.92;
    const sx = Math.round(scrollVx), sy = Math.round(scrollVy);
    if (!sx && !sy) { inertiaRaf = 0; return; }
    sendScroll(sx, sy);
    inertiaRaf = requestAnimationFrame(tick);
  };
  inertiaRaf = requestAnimationFrame(tick);
}
function fingerDown(event) {
  const rolling = !!inertiaRaf;  // a tap that stops the scrolling is not a click
  stopInertia();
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
  if (fingers.size === 1) touch = { onPad: pad.contains(on), since: event.timeStamp, button: buttonHeld(), strayed: rolling ? SLOP : 0, most: 1 };
  else if (touch) Object.assign(touch, { most: fingers.size, two: apart(), does: null });
}
// Send every move immediately. During a drag only pan and draw the pointer when presenting the
// corresponding picture. A static desktop may never send a matching frame.
const DRAG_LIMIT = 256, DRAG_TRIPS = 3, DRAG_WAIT = 250, MAX_DRAG_WAIT = 1000;  // ms
const drag = new Map();
let dragTimer, dragWait = DRAG_WAIT;
const buttonHeld = () => held.has(BUTTONS[0]) || held.has(BUTTONS[2]);
function waitForDrag(extend = true) {
  clearTimeout(dragTimer);
  // Once a frame has echoed this gesture, a brief freeze should keep the pointer on the window.
  // A new gesture on a still desktop still gets the shorter fallback.
  const synced = touch?.immediate === false, waitingAt = aim;
  if (drag.size) dragTimer = setTimeout(() => {
    // The first echo can also arrive late. Give an ongoing drag one extra
    // interval before switching to local motion. A stationary finger never waits twice.
    if (extend && touch && !touch.immediate && buttonHeld() && aim !== waitingAt) return waitForDrag(false);
    if (touch && !touch.immediate) {
      // Keep the IDs through the fallback so a delayed first picture can still anchor the pointer.
      touch.immediate = true;
      pan(aim);
      dragTimer = setTimeout(finishDrag, MAX_DRAG_WAIT);
    } else finishDrag();
  }, synced ? MAX_DRAG_WAIT + dragWait : dragWait);
}
function finishDrag() {
  clearTimeout(dragTimer);
  drag.clear();
  if (shownAt !== aim) pan(aim);
}
function resetFingers() {
  fingers.clear();
  touch = null;
  finishDrag();
  for (const button of pad.querySelectorAll(MOUSE_BUTTONS)) button.classList.remove('down');
}
function followDrag(move) {
  const position = drag.get(move);
  if (!position) return;
  if (touch) touch.immediate = false;
  for (const id of drag.keys()) {
    drag.delete(id);
    if (id === move) break;
  }
  pan(position);
  waitForDrag();
}
function touchPosition() {
  moveTo(Math.round(aim.x * POINTER_RANGE), Math.round(aim.y * POINTER_RANGE));
  positioned = true;
  if (!buttonHeld() || shownAt === aim) return finishDrag();
  // While video is stalled, move locally but keep tracking IDs so the next frame can resync.
  if (touch?.immediate) pan(aim);
  if (drag.size === DRAG_LIMIT) drag.delete(drag.keys().next().value);
  drag.set(moves & MASK24, aim);  // the tag holds the low 24 bits
  if (drag.size === 1) waitForDrag();
}
function fingerMove(event) {
  const was = fingers.get(event.pointerId), now = { x: event.clientX, y: event.clientY };
  if (!was || !touch) return;
  fingers.set(event.pointerId, now);
  if (touch.onPad && touch.most === 1) {
    const dx = now.x - was.x, dy = now.y - was.y;
    touch.strayed += Math.hypot(dx, dy);
    if (!viewport || (!dx && !dy) || (!buttonHeld() && touch.strayed < SLOP)) return;
    const move = (start, delta, size) => clamp(start + delta * SPEED / size, 0, 1);
    aim = { x: move(aim.x, dx, viewport.w), y: move(aim.y, dy, viewport.h) };
    touchPosition();
  } else if (fingers.size === 2) {
    const two = apart(), from = touch.two, spread = two.distance / from.distance;
    if (!touch.onPad) {
      zoom = clamp(zoom * spread, 1, MOST_ZOOM);
      place();
      reportDisplay();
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
    if (touch.does === 'scroll') {
      const sx = Math.round((from.x - two.x) * SCROLL), sy = Math.round((two.y - from.y) * SCROLL);
      sendScroll(sx, sy);
      const now = performance.now();
      if (lastScrollAt && now > lastScrollAt) {
        scrollVx = scrollVx * 0.6 + sx * 0.4;
        scrollVy = scrollVy * 0.6 + sy * 0.4;
      }
      lastScrollAt = now;
    }
    if (touch.does) touch.two = two;
  }
}
function fingerUp(event) {
  if (!fingers.delete(event.pointerId) || !touch) return;
  if (fingers.size === 2) touch.two = apart();  // the two that remain of more begin anew
  if (fingers.size) return;
  // A tap: one finger, down and up at once in one place. With the button held already it changes nothing.
  const tapped = touch.onPad && !touch.button && touch.most === 1 && touch.strayed < SLOP
    && event.type === 'pointerup' && event.timeStamp - touch.since < TAP;
  if (tapped) {
    key(BUTTONS[0], true);
    key(BUTTONS[0], false);
  } else if (touch.does === 'scroll' && performance.now() - lastScrollAt < 80) {
    startInertia();
  }
  touch = null;
}
if (TOUCH) {
  pad.append($('pill'));  // Share the row with Keyboard and Fit, even when the connection status is long.
  addEventListener('blur', resetFingers);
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
    if (held.has(code) && !event.isPrimary) return;
    finger = event.pointerId;
    button.setPointerCapture(finger);
    press(true);
  };
  button.onpointerup = button.onpointercancel = button.onlostpointercapture = event => {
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
  if (/[\uD800-\uDBFF]/.test(typed[same - 1])) same--;  // half a character is none
  for (const _ of typed.slice(same)) tap(BACKSPACE);
  if (now.length > same) {
    noteInput();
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
  if (open) typing.focus({ preventScroll: true });
  else typing.blur();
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
