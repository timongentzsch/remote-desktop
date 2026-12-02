// The window with several machines, against one host in a container: /machines is stood in for in the page, and
// the machine "other.test" is the same host reached under another name (its WebSocket and WebTransport are sent
// to the page's host), so that two sessions run side by side. Arguments: the page's address, and the seconds a
// hidden session lives (60).
import { writeFileSync } from 'node:fs';
import { sleep, withPage } from './browser.mjs';
const [address, life = '60'] = process.argv.slice(2);
const host = new URL(address).host;
const standIn = `
  const listed = [
    { name: 'rd-rate-host', address: 'https://${host}', system: 'linux', version: '0.15.0', here: true },
    { name: 'other', address: 'https://other.test:8765', system: 'macOS', version: '0.16.0', viewers: 1, here: false },
    { name: 'old', address: 'https://old.test', system: 'windows', version: '0.15.2', here: false },
  ];
  const fetching = window.fetch;
  window.fetch = (url, ...rest) => url === '/machines' ? Promise.resolve(new Response(JSON.stringify(listed))) : fetching(url, ...rest);
  const mapped = url => String(url).replace('other.test:8765', '${host}').replace('other.test', '${new URL(address).hostname}');
  const Socket = WebSocket;
  window.opened = [];
  window.WebSocket = class extends Socket { constructor(url, ...rest) { super(mapped(url), ...rest); opened.push(String(url)); } };
  const Transport = window.WebTransport;
  if (Transport) window.WebTransport = class extends Transport { constructor(url, ...rest) { super(mapped(url), ...rest); } };`;
// With SHOTS naming a folder, what the page shows at a few steps is saved there as PNG.
const shoot = async (command, name) => process.env.SHOTS &&
  writeFileSync(`${process.env.SHOTS}/${name}.png`, Buffer.from((await command('Page.captureScreenshot', {})).data, 'base64'));
const say = (what, result, good) => { console.log(good ? 'ok  ' : 'FAIL', what, JSON.stringify(result)); if (!good) process.exitCode = 1; };

await withPage(address, async ({ command, connect, evaluate }) => {
  await command('Page.enable', {});
  await command('Page.addScriptToEvaluateOnNewDocument', { source: standIn });
  await command('Page.reload', {});
  await sleep(1500);
  const listed = () => evaluate(`JSON.stringify([document.body.classList.contains('picks'), $('machines').parentElement === $('picker'),
    ...[...$('machines').querySelectorAll('button:not(#add, .remove)')].map(b => [b.textContent, b.className, b.ariaCurrent, b.disabled])])`).then(JSON.parse);
  let r = await listed();
  say('the list: this machine first, then the others with their systems; one with somebody connected says so; the old one says so and is not offered', r,
    r[0] && r[1] && r[2][0] === 'rd-rate-hostlinux' && r[3][0] === 'othermacOSin use' && r[4][0] === 'oldupdate this machine' && r[4][3] === true && r[2][2] === 'true');
  // The login: the options and the settings folded under one line.
  const folded = () => evaluate(`JSON.stringify([$('more').textContent, ...[login.fullscreen.closest('label'), settings].map(e => getComputedStyle(e).display)])`).then(JSON.parse);
  r = [await folded()];
  await shoot(command, 'login');
  await evaluate(`$('more').click(); true`);
  r.push(await folded());
  await shoot(command, 'login-settings');
  await evaluate(`$('more').click(); true`);
  r.push(await folded());
  say('the login: options and settings folded under "Settings", opened and closed by it', r,
    r[0][1] === 'none' && r[0][2] === 'none' && r[1][1] !== 'none' && r[1][2] !== 'none' && r[2][1] === 'none');
  r = JSON.parse(await evaluate(`const seen = [$('pick').textContent, $('machines').hidden, !!$('picker').closest('.connect')];
    $('pick').click(); seen.push($('machines').hidden); JSON.stringify(seen)`));
  await shoot(command, 'login-list');
  r.push(await evaluate(`$('pick').click(); $('machines').hidden`));
  say('on the login, the name with its system opens the list under it, and closes it', r, r[0] === 'rd-rate-hostlinux' && r[1] && r[2] && !r[3] && r[4]);
  await connect();
  await sleep(5000);
  const state = () => evaluate(`JSON.stringify({ shown: shown.machine.name, connected: connected(), pill: $('pill-text').textContent.split(' / ').slice(0, 1).concat($('pill-text').textContent.includes('UDP') ? 'UDP' : 'TCP').join(' '), opened: opened.length,
    sessions: machines.filter(m => m.session).map(m => [m.name, m.session.live, !!m.session.hidden, m.session.socket?.readyState]),
    marks: [...$('machines').querySelectorAll('button:not(#add)')].map(b => b.className), canvas: [canvas.width, canvas.height] })`).then(JSON.parse);
  // Frames drawn in the next two seconds.
  const drawn = () => evaluate(`(async () => { const draw = context.drawImage.bind(context); let count = 0;
    context.drawImage = (...a) => { count++; draw(...a); }; await new Promise(done => setTimeout(done, 2000)); context.drawImage = draw; return count; })()`);
  r = await state();
  say('this machine connected, over UDP', r, r.connected && r.pill.endsWith('UDP') && r.opened === 1);
  r = JSON.parse(await evaluate(`(async () => JSON.stringify([document.documentElement.dataset.viewers, (await (await fetch('/')).text()).match(/data-viewers="(\\d+)"/)[1]]))()`));
  say('the page says how many are connected: none as it opened, one now', r, r[0] === '0' && r[1] === '1');
  // Hidden after its peek, the pill leaves a line of itself at the edge; a press where it comes in opens the
  // menu and is not sent, one elsewhere is. A Chrome without a mouse, as in a container, keeps the pill in sight
  // as a phone does (hover: none), which is undone here.
  await evaluate(`document.head.insertAdjacentHTML('beforeend', '<style>body .pill { translate: 0 calc(var(--away, 1) * (100% + var(--edge) - var(--sliver))); }</style>'); true`);
  await sleep(1000);
  await evaluate(`window.sent = []; const sending = shown.socket.send.bind(shown.socket);
    shown.socket.send = data => { typeof data === 'string' && data.startsWith('["key"') && sent.push(data); sending(data); }; true`);
  const press = async ([x, y]) => {
    for (const type of ['mousePressed', 'mouseReleased']) await command('Input.dispatchMouseEvent', { type, x, y, button: 'left', clickCount: 1 });
    await sleep(300);
  };
  const pillAt = await evaluate(`JSON.stringify([innerHeight - $('pill').getBoundingClientRect().top, (o => [o.left + $('pill').offsetLeft + $('pill').offsetWidth / 2, o.top + $('pill').offsetTop + $('pill').offsetHeight / 2])($('pill').parentElement.getBoundingClientRect())])`).then(JSON.parse);
  await shoot(command, 'pill-hidden');
  await press(pillAt[1]);
  r = JSON.parse(await evaluate(`JSON.stringify([settings.hidden, sent.length])`));
  await evaluate(`showPanel(false); true`);
  await press([400, 300]);
  r.push(...JSON.parse(await evaluate(`JSON.stringify([settings.hidden, sent])`)));
  say('the hidden pill: a line of it in sight; a press at its place opens the menu, sent nothing; one elsewhere is sent', [pillAt[0], ...r],
    pillAt[0] > 0 && pillAt[0] <= 4 && r[0] === false && r[1] === 0 && r[2] === true && r[3].join() === '["key",272,1],["key",272,0]');
  // A still screen says so; the numbers stay in one line under the actions.
  r = JSON.parse(await evaluate(`showStatistics(0, { encode: 1, send: 1, network: 1, decode: 1 }, 100, 5000, false, 'UDP');
    JSON.stringify([$('now-fps').textContent, $('pill-text').textContent, [...document.querySelectorAll('.now output')].map(o => o.textContent).join(' · '), settings.querySelector('.actions').nextElementSibling === $('amiss')])`));
  say('a still screen: "still" in the menu and the pill instead of 0 fps', r, r[0] === 'still' && r[1].startsWith('still / 4 ms') && /^still · 4 ms · \d+ × \d+ · UDP$/.test(r[2]) && r[3]);
  // The Keys row sends this machine's combinations, each key down in turn and up the other way round.
  await evaluate(`sent.length = 0; $('combo').value = 'ControlLeft AltLeft KeyT'; $('combo').dispatchEvent(new Event('change', { bubbles: true })); true`);
  await sleep(300);
  r = JSON.parse(await evaluate(`JSON.stringify([[...$('combo').options].map(o => o.text), sent, opened.length, $('combo').value])`));
  say('Keys: linux\'s combinations; Ctrl+Alt+T sent as presses, no reconnect', r,
    r[0].includes('Super+L') && r[1].join() === '["key",29,1],["key",56,1],["key",20,1],["key",20,0],["key",56,0],["key",29,0]' && r[2] === 1 && r[3] === '');
  // The clipboard's note at the pill, gone after a few seconds.
  r = [await evaluate(`noteClipboard('from rd-rate-host', 'image', sizeText(340e3)); [$('note').textContent, document.body.classList.contains('pill-shown')].join()`)];
  await sleep(500);
  await shoot(command, 'clipboard-note');
  await sleep(3000);
  r.push(await evaluate(`$('note').hidden`));
  say('the clipboard\'s note: shown with the pill, then gone', r, r[0] === 'copied from rd-rate-host · image · 340 kB,true' && r[1] === true);
  if (process.env.SHOTS) {
    await evaluate(`$('pill').click(); $('pick').click(); true`);
    await sleep(300);
    await shoot(command, 'desktop-menu');
    await evaluate(`pick(false); settings.shown.checked = true; showChoices(); true`);
    await sleep(1500);
    await shoot(command, 'desktop-menu-pinned');
    await evaluate(`settings.shown.checked = false; showChoices(); $('pill').click(); true`);
  }
  const click = name => evaluate(`[...$('machines').querySelectorAll('button')].find(b => b.textContent.startsWith('${name}')).click(); true`);
  await click('other');
  await sleep(1000);
  r = await state();
  say('"other" shown without "Connect on open": its login, not connected, this machine hidden and open', r, r.shown === 'other' && !r.connected && r.opened === 1 && JSON.stringify(r.sessions[0]) === '["rd-rate-host",true,true,1]');
  await connect();
  await sleep(4000);
  r = await state();
  say('"other" after Connect: it connected, this machine hidden with its connection open', r, r.shown === 'other' && r.connected && r.opened === 2 && JSON.stringify(r.sessions[0]) === '["rd-rate-host",true,true,1]' && r.marks[0] === 'live' && r.marks[1] === 'live');
  r = [await drawn(), (await state()).pill];
  say('"other" streams', r, r[0] > 30);
  await sleep(3000);
  await click('rd-rate-host');
  await sleep(1500);
  r = [await drawn(), await state()];
  say('back to this machine within the minute: it goes on, no new connection', r, r[0] > 30 && r[1].opened === 2 && r[1].connected && JSON.stringify(r[1].sessions[1]) === '["other",true,true,1]');
  await sleep(2000);
  r = await state();
  say('and its video is back on UDP', r.pill, r.pill.endsWith('UDP'));
  // Away and back at once, while video still takes UDP: a frame to begin with is asked for over UDP.
  await evaluate(`window.failures = 0; true`);
  await click('other');
  await sleep(300);
  await click('rd-rate-host');
  await sleep(500);
  r = [await drawn(), await state()];
  say('away for 0.3 s and back: it goes on at once, no new connection', r, r[0] > 30 && r[1].opened === 2 && r[1].pill.endsWith('UDP'));
  console.log(`waiting ${+life + 5} s with "other" hidden`);
  await sleep((+life + 5) * 1000);
  r = await state();
  say('"other", hidden for longer than that, has ended and is marked so', r, JSON.stringify(r.sessions[1]) === '["other",false,true,3]' && r.marks[1] === '' && r.connected);
  await evaluate(`login.auto.checked = true; true`);
  await click('other');
  await sleep(4000);
  r = [await drawn(), await state()];
  say('"other" shown again with "Connect on open": it connects by itself, and streams', r, r[0] > 30 && r[1].opened === 3 && r[1].connected);
  // "+" adds a machine by its name: it asks for a password, which is kept with it.
  await evaluate(`$('add').click(); $('adding').value = 'third.test:9999'; $('adding').dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter' })); true`);
  await sleep(500);
  r = JSON.parse(await evaluate(`JSON.stringify([shown.machine.name, connected(), getComputedStyle(login.password).display, document.activeElement === login.password, [...$('machines').querySelectorAll('button:not(#add, .remove)')].map(b => b.textContent + ':' + b.className), JSON.parse(localStorage.machines)['third.test:9999']])`));
  say('"+" with third.test:9999: shown, its login asks for the password, its mark says so, kept', r, r[0] === 'third' && !r[1] && r[2] !== 'none' && r[3] && r[4][3] === 'third:asks' && r[5].address === 'https://third.test:9999');
  r = JSON.parse(await evaluate(`JSON.stringify(Object.keys(JSON.parse(localStorage.machines)))`));
  say('settings and passwords kept per machine, by host', r, r.includes(host) && r.includes('other.test:8765'));
  // Settings are the machine's own: changed for "other", they are not this machine's.
  await click('other');
  await sleep(3000);
  await evaluate(`settings.fps.value = '30'; settings.dispatchEvent(new Event('change')); true`);
  await sleep(500);
  await click('rd-rate-host');
  await sleep(1000);
  r = JSON.parse(await evaluate(`JSON.stringify([settings.fps.value, JSON.parse(localStorage.machines)['other.test:8765'].settings.fps])`));
  say('a setting changed for "other" stays its own', r, r[0] === '60' && r[1] === '30');
  // A machine listed before but not now, and "third" used last.
  await evaluate(`const stored = JSON.parse(localStorage.machines); stored['gone.test'] = { listed: { name: 'gone', system: 'windows' } };
    stored['third.test:9999'].used = Date.now(); localStorage.machines = JSON.stringify(stored); true`);
  await command('Page.reload', {});
  await sleep(2000);
  r = (await listed()).slice(2).map(b => b[0].replace(/^(rd-rate-hostlinux)in use$/, '$1') + ':' + b[1] + (b[3] ? ':disabled' : ''));
  say('after a reload: the added machine used last right after this one, the one gone greyed as offline', r,
    r.join() === 'rd-rate-hostlinux:,third:asks,othermacOSin use:,oldupdate this machine::disabled,gonewindowsoffline:offline:disabled');
  await evaluate(`$('pick').click(); true`);
  await shoot(command, 'login-list-after');
  await evaluate(`$('machines').querySelector('.remove').click(); true`);
  r = JSON.parse(await evaluate(`JSON.stringify([[...$('machines').querySelectorAll('.remove')].length, machines.map(m => m.name), 'third.test:9999' in JSON.parse(localStorage.machines)])`));
  say('× beside the added machine (only there) takes it off the list and forgets it', r, r[0] === 0 && r[1].join() === 'rd-rate-host,other,old,gone' && r[2] === false);
});

// A phone, during a session: the name heads the menu and opens the list there.
await withPage(address, async ({ command, connect, evaluate }) => {
  await command('Emulation.setDeviceMetricsOverride', { width: 390, height: 844, deviceScaleFactor: 3, mobile: true });
  await command('Emulation.setTouchEmulationEnabled', { enabled: true, maxTouchPoints: 5 });
  await command('Page.enable', {});
  await command('Page.addScriptToEvaluateOnNewDocument', { source: standIn });
  await command('Page.reload', {});
  await sleep(1500);
  await connect();
  await sleep(4000);
  const r = JSON.parse(await evaluate(`$('pill').click(); $('pick').click(); JSON.stringify([settings.firstElementChild === $('picker'), $('machines').hidden, [...$('machines').children].filter(c => !c.hidden).map(c => c.textContent.trim()), connected()])`));
  await shoot(command, 'phone-menu');
  say('phone: the name heads the menu and opens the list there', r, r[0] && !r[1] && r[2].length === 4 && r[3]);
});

// A browser without WebTransport: video takes the WebSocket, where no frame can be asked for; shown again, the
// session begins anew.
await withPage(address, async ({ command, connect, evaluate }) => {
  await command('Page.enable', {});
  await command('Page.addScriptToEvaluateOnNewDocument', { source: standIn + 'window.WebTransport = undefined;' });
  await command('Page.reload', {});
  await sleep(1500);
  await evaluate(`login.auto.checked = true; true`);  // a machine shown connects by itself, as the steps want
  await connect();
  await sleep(4000);
  const click = name => evaluate(`[...$('machines').querySelectorAll('button')].find(b => b.textContent.startsWith('${name}')).click(); true`);
  await click('other');
  await sleep(3000);
  await click('rd-rate-host');
  await sleep(3000);
  let r = JSON.parse(await evaluate(`JSON.stringify([connected(), opened.length, $('pill-text').textContent])`));
  say('TCP only: back to this machine, a new connection, connected over TCP', r, r[0] && r[1] === 3 && r[2].endsWith('TCP'));
  // A connection that drops is taken up again: for how long is said, with Cancel, which stops and shows the login.
  await evaluate(`shown.socket.close(); true`);
  await sleep(300);
  r = JSON.parse(await evaluate(`JSON.stringify([document.body.classList.contains('waiting'), $('retrying').textContent, getComputedStyle($('give-up').parentElement).display])`));
  await shoot(command, 'reconnecting');
  await sleep(3000);
  r.push(await evaluate(`connected() && !document.body.classList.contains('waiting')`));
  await evaluate(`shown.socket.close(); true`);
  await sleep(300);
  await evaluate(`$('give-up').click(); true`);
  await sleep(2500);
  r.push(...JSON.parse(await evaluate(`JSON.stringify([connected(), $('summary').textContent, opened.length])`)));
  say('reconnecting: says for how long, comes back; Cancel ends the tries and shows the login', r,
    r[0] && r[1] === 'Trying for 0 s' && r[2] === 'flex' && r[3] && r[4] === false && r[5] === 'Disconnected' && r[6] === 4);
});
