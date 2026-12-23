// The page as a phone has it, emulated in headless Chrome: each gesture of the fingers, on the picture and on
// the trackpad, and what the page makes of it. The host is sent nothing of it: what the page would send is kept
// and looked at, so any host will do, and a password-less one is logged in to as it is.
//     node fingers-check.mjs https://HOST/
import assert from 'node:assert/strict';
import { sleep, withPhone } from './browser.mjs';
await withPhone(process.argv[2], async ({ command, connect, evaluate, reload }) => {
  const expectSize = async (selected, size, display) =>
    assert.deepEqual(await evaluate('({ selected: settings.size.value, ...videoSize() })'), { selected, size, display });
  await expectSize('auto', 'auto', 1920);
  assert.deepEqual(await evaluate('[...settings.size.options].map(o => o.value)'), ['auto', 'compact', 'host']);
  // A saved sound preference from the old hidden Host control must not disable adaptation.
  await evaluate('localStorage.settings = JSON.stringify({ size: "host", sound: "off" })');
  await reload();
  await expectSize('auto', 'auto', 1920);
  assert.equal(await evaluate('settings.sound.value'), 'off');
  for (const [size, sent, limit] of [['compact', 'auto', 1280], ['host', 'host', 2532], ['auto', 'auto', 1920]]) {
    await evaluate(`settings.size.value = '${size}'; settings.size.dispatchEvent(new Event('change', {bubbles:true}))`);
    await reload();
    await expectSize(size, sent, limit);
  }
  await connect("window.WebTransport = undefined; settings.cursor.value='no'");
  await sleep(4000);
  await evaluate(`window.sent = []; socket.send = data => {
    if (typeof data !== 'string') return;
    const message = JSON.parse(data);
    if (!['ping', 'decode', 'display'].includes(message[0])) sent.push(message);
  }; true`);
  const clear = () => evaluate('sent.length = 0');
  const kinds = '[...new Set(sent.map(m => m[0]))]';
  const centre = 'element => { const r = element.getBoundingClientRect(); return [r.left + r.width / 2, r.top + r.height / 2]; }';
  const middle = element => evaluate(`(${centre})(${element})`);
  const [, padY] = await middle("$('pad')"), pictureY = 200;
  // The fingers that are down, as [x, y] or [x, y, which finger]; for touchEnd, those that lift, or none for all.
  const touch = (type, points) => command('Input.dispatchTouchEvent', { type, touchPoints: points.map(([x, y, id], index) => ({ x, y, id: id ?? index })) });
  // A finger put down on a point and lifted, then a wait in ms.
  const tap = async (point, wait) => { await touch('touchStart', [point]); await touch('touchEnd', []); await sleep(wait); };
  // Scrolling rolls on for a while after the fingers lift.
  const still = async () => { while (await evaluate('!!inertiaRaf')) await sleep(50); };
  const gesture = async (frames) => {
    await still();
    await clear();
    await touch('touchStart', frames[0]);
    for (const frame of frames.slice(1)) { await touch('touchMove', frame); await sleep(12); }
    await touch('touchEnd', []);
    await sleep(120);
    return evaluate(`({
      zoom: Math.round(zoom * 100) / 100, page: visualViewport.scale, kinds: ${kinds},
      scrolled: sent.filter(m => m[0] === 'scroll').reduce(([x, y], [, dx, dy]) => [x + dx, y + dy], [0, 0]),
      keys: sent.filter(m => m[0] === 'key').map(m => m.slice(1).join(':')).slice(0, 4)
    })`);
  };
  const pinch = (y, from, to) => Array.from({ length: 12 }, (_, i) => { const s = from + (to - from) * i / 11; return [[195 - s, y], [195 + s, y]]; });
  const drag2 = (y, by) => Array.from({ length: 12 }, (_, i) => [[150, y + by * i / 11], [240, y + by * i / 11]]);
  const drag1 = (y, by) => Array.from({ length: 12 }, (_, i) => [[150 + by * i / 11, y]]);
  const say = (what, result, good) => { console.log(good ? 'ok  ' : 'FAIL', what, JSON.stringify(result)); if (!good) process.exitCode = 1; };
  let r;
  r = await evaluate(`[getComputedStyle(document.body).touchAction, getComputedStyle($('pad')).userSelect, getComputedStyle(document.querySelector('.typing')).userSelect]`);
  say('the browser neither zooms the page nor marks its text, and the field typed into takes text', r, r.join() === 'none,none,text');
  r = await gesture([[[150, padY]]]);
  say('first tap positions the host pointer before clicking', r, r.kinds.join() === 'move,key' && r.keys.join() === '272:1,272:0');
  r = await gesture(pinch(pictureY, 30, 100)); say('picture, pinch out: zooms here, sends nothing', r, r.zoom > 2 && !r.kinds.length && r.page === 1);
  const zoomed = r.zoom;
  r = await gesture(drag2(pictureY, 120)); say('picture, two fingers dragged: nothing', r, r.zoom === zoomed && !r.kinds.length);
  r = await gesture(drag1(pictureY, 150)); say('picture, one finger dragged: nothing', r, !r.kinds.length);
  r = await gesture([[[150, pictureY]]]); say('picture, tap: nothing', r, !r.kinds.length);
  r = await gesture(pinch(padY, 30, 62)); say('trackpad, pinch out: Ctrl held, scrolls up, no zoom here', r, r.zoom === zoomed && r.scrolled[1] > 300 && r.keys[0] === '29:1' && r.keys[1] === '29:0');
  r = await gesture(pinch(padY, 62, 30)); say('trackpad, pinch in: scrolls down', r, r.scrolled[1] < -300);
  r = await gesture(drag2(padY, 60)); say('trackpad, two fingers dragged: scrolls, no Ctrl', r, r.scrolled[1] !== 0 && !r.keys.length && r.zoom === zoomed);
  r = await gesture(drag1(padY, 100)); say('trackpad, one finger dragged: moves the pointer', r, r.kinds.join() === 'move');
  r = await gesture([[[150, padY]]]); say('trackpad, tap: a click', r, r.keys.join() === '272:1,272:0');
  r = await gesture([[[150, padY], [240, padY]]]); say('trackpad, two-finger tap: nothing', r, !r.kinds.length);
  // A second finger that joins one already resting, and both moved: a scroll all the same.
  await clear();
  await touch('touchStart', [[150, padY]]);
  await sleep(400);
  await touch('touchStart', [[150, padY], [240, padY]]);
  for (let y = padY; y <= padY + 60; y += 6) await touch('touchMove', [[150, y], [240, y]]);
  await touch('touchEnd', []);
  await sleep(120);
  r = await evaluate(kinds);
  say('trackpad, a finger joins a resting one and both move: scrolls, no button', r, r.join() === 'scroll');
  await gesture(drag2(padY, 60));
  r = await evaluate('!!inertiaRaf');
  await tap([150, padY], 120);
  const clicked = await evaluate(`sent.some(m => m[0] === 'key')`);
  say('trackpad, a tap while scrolling rolls on: stops it, no click', [r, clicked], r && !clicked && !await evaluate('!!inertiaRaf'));
  // The buttons along the trackpad's bottom edge: down while a finger is on them. The pointer's place goes first.
  const [left, right] = await evaluate(`Array.from(document.querySelectorAll('[data-button]'), ${centre})`);
  const keys = () => evaluate(`sent.map(m => m[0] === 'key' ? m.slice(1).join(':') : m[0])`);
  await clear();
  await touch('touchStart', [[...left, 0]]);
  r = await keys(); say('Left button, finger down: the button is down', r, r.join() === 'move,272:1');
  await touch('touchStart', [[...left, 0], [200, padY, 1]]);
  for (let x = 200; x <= 300; x += 10) await touch('touchMove', [[...left, 0], [x, padY, 1]]);
  await touch('touchEnd', [[300, padY, 1]]);
  await sleep(120);
  r = [...new Set(await keys())]; say('Left button held, another finger moved and lifted: the pointer moves, the button stays down', r, r.join() === 'move,272:1');
  await touch('touchStart', [[...left, 0], [200, padY, 1]]);
  await touch('touchEnd', [[200, padY, 1]]);
  await sleep(120);
  r = [...new Set(await keys())]; say('Left button held, a tap on the trackpad: no click of its own', r, r.join() === 'move,272:1');
  await touch('touchEnd', []);
  await sleep(120);
  r = await keys(); say('Left button, finger up: the button is let go', r.slice(-1), r.at(-1) === '272:0' && r.filter(k => k === '272:0').length === 1);
  await clear();
  await tap(right, 120);
  r = await keys(); say('Right button, pressed and let go: a right click', r, r.join() === 'move,273:1,move,273:0');
  await sleep(600);
  // The page's own controls still take a tap: the pill opens the panel.
  await tap(await middle(`$('pill')`), 300);
  r = await evaluate(`document.body.classList.contains('panel-open')`);
  say('a tap on the pill opens the panel', r, r === true);
  await tap(await middle(`$('more')`), 300);
  r = await evaluate(`(() => {
    const info = $('pointer-info');
    info.style.minHeight = '100vh'; // Force overflow even on a tall phone.
    const panel = settings.getBoundingClientRect(), actions = $('leave').getBoundingClientRect();
    const visible = panel.top >= visualViewport.offsetTop && panel.bottom <= visualViewport.offsetTop + visualViewport.height
      && actions.bottom <= panel.bottom && actions.height > 0;
    settings.scrollTop = settings.scrollHeight;
    const reachable = settings.scrollTop > 0 && info.getBoundingClientRect().bottom <= actions.top;
    info.style.minHeight = '';
    return visible && reachable && $('pill').getBoundingClientRect().left >= $('fit').getBoundingClientRect().right;
  })()`);
  say('settings scroll within the visible area, with actions and Fit reachable', r, r);
  await tap([150, padY], 300);
  // Fit, shown while the picture is zoomed, brings it back, and the keyboard's button still takes its tap.
  await tap(await middle(`$('fit')`), 200);
  r = await evaluate(`zoom`);
  say('a tap on Fit shows the whole picture again', r, r === 1);
  await tap(await middle(`$('keys')`), 300);
  r = await evaluate(`$('keys').getAttribute('aria-pressed')`);
  say('a tap on the keyboard button switches it on', r, r === 'true');
  // The key bar, which the keyboard's button brings up with the phone's keyboard: its keys take a tap, Ctrl stays
  // down until a key was typed with it, the field typed into keeps the focus, and every key is in sight.
  const tapKey = async code => {
    await clear();
    await tap(await middle(`keybar.querySelector('[value="${code}"]')`), 200);
    return keys();
  };
  r = await tapKey(1); say('key bar, Esc tapped: pressed and let go', r, r.join() === '1:1,1:0');
  r = await tapKey(29); say('key bar, Ctrl tapped: held', r, r.join() === '29:1');
  r = await tapKey(103); say('key bar, Up tapped with Ctrl held: pressed, then both let go', r, r.join() === '103:1,103:0,29:0');
  r = await evaluate(`[document.activeElement.id, keybar.scrollWidth <= keybar.clientWidth]`);
  say('the field typed into kept the focus, and the key bar is as wide as the window', r, r.join() === 'typing,true');
  await tap(await middle(`$('keys')`), 300);
  await evaluate(`zoom = 3.33; place(); true`);
  // A finger whose end never came must not spoil the next gesture.
  await sleep(300);
  await evaluate(`fingers.set(99, { x: 5, y: 5 }); true`);
  r = await gesture(drag1(padY, 100)); say('trackpad, after a lost finger: still one finger moving the pointer', r, r.kinds.join() === 'move');
  // Three fingers, one lifted: the two that remain do not jump the zoom.
  await clear();
  await touch('touchStart', [[100, pictureY], [130, pictureY], [330, pictureY]]);
  await touch('touchMove', [[100, pictureY], [130, pictureY], [331, pictureY]]);
  await touch('touchEnd', [[130, pictureY, 1]]);
  await touch('touchMove', [[100, pictureY, 0], [332, pictureY, 2]]);
  const after = await evaluate(`Math.round(zoom * 100) / 100`);
  await touch('touchEnd', []);
  say('picture, three fingers then two, moved a pixel: the zoom does not jump', { zoom: after }, Math.abs(after - 3.33) < .05);
  r = await evaluate(`(() => {
    pointer.reset();
    const point = $('point'), previous = sourceSize;
    sourceSize = { width: 1920, height: 1080 };
    const check = (width, height, x, y) => [1, 4, 12, 1].every(times => {
      zoom = times; place();
      const p = point.getBoundingClientRect(), c = canvas.getBoundingClientRect();
      const sx = c.width / sourceSize.width, sy = c.height / sourceSize.height;
      return Math.abs(p.width - width * sx) < .1 && Math.abs(p.height - height * sy) < .1
        && Math.hypot(p.left + x * sx - c.left - shownAt.x * c.width, p.top + y * sy - c.top - shownAt.y * c.height) < .1;
    });
    const arrow = check(16, 24, 0, 0);
    const packet = new Uint8Array(9 + 4 * 32 * 28);
    packet.set([POINTER, 0, 32, 0, 28, 0, 7, 0, 12]);
    pointer.update(packet.buffer);
    const host = check(32, 28, 7, 12);
    sourceSize = previous;
    zoom = 4; place();
    pointer.reset(true);
    return { arrow, host, streamed: getComputedStyle(point).display };
  })()`);
  say('both pointer shapes zoom with the desktop around their hotspots', r, r.arrow && r.host && r.streamed === 'none');
  // Model a delayed frame, a missing frame and a resolution change during a fine drag.
  r = await evaluate(`(async () => {
    pointer.reset();
    aim = shownAt = CENTRE;
    place();
    const error = ({x, y}) => {
      const p = $('point').getBoundingClientRect(), r = canvas.getBoundingClientRect();
      return Math.hypot(p.left - r.left - x * r.width, p.top - r.top - y * r.height);
    };
    key(BUTTONS[0], true);
    const finger = { pointerId: 1, isPrimary: true, clientX: 140, clientY: ${padY}, preventDefault() {} };
    fingerDown(finger);
    const step = () => {
      finger.clientX += 2;
      finger.clientY += 1;
      fingerMove(finger);
      return { id: moves & MASK24, position: aim };
    };
    const first = step(), lost = step(), last = step();
    // Keep the pointer on the last picture even if the first echo takes longer than a still-screen timeout.
    await new Promise(resolve => setTimeout(resolve, dragWait + 30));
    const waiting = error(CENTRE);
    followDrag(first.id);
    await new Promise(resolve => setTimeout(resolve, DRAG_WAIT + 30));
    const during = error(first.position);
    canvas.width /= 2; canvas.height /= 2; place();
    key(BUTTONS[0], false);
    fingerUp({ ...finger, type: 'pointerup' });
    followDrag(last.id);
    followDrag(lost.id);
    const drop = error(last.position);
    key(BUTTONS[0], true);
    fingerDown(finger);
    const still = step();
    await new Promise(resolve => setTimeout(resolve, dragWait + 30));
    const stalled = error(still.position);
    const resumed = step();
    const fallback = error(resumed.position);
    followDrag(still.id);  // the frame that timed out can still resynchronize the gesture
    const late = error(still.position);
    followDrag(resumed.id);
    const next = step();
    const synced = error(resumed.position);
    followDrag(next.id);
    key(BUTTONS[0], false);
    fingerUp({ ...finger, type: 'pointercancel' });
    return { moved: first.position.x > CENTRE.x, waiting, during, drop, stalled, fallback, late, synced, pending: drag.size };
  })()`);
  say('zoomed drag follows frames, falls back on a still screen and resyncs after a stall', r,
    r.moved && !r.pending && Math.max(r.waiting, r.during, r.drop, r.stalled, r.fallback, r.late, r.synced) < 1);
});
