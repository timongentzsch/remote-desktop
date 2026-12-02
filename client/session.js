// The page's common ground: its elements, what the host's messages are made of, the session shown and how
// to send to it; then a session's connection: logging in, what the host says, and taking it up again.
const $ = id => document.getElementById(id);
const canvas = document.querySelector('canvas'), login = $('login'), settings = $('settings');
const SAVED = ['bitrate', 'patience', 'fps', 'size', 'chroma', 'cursor', 'sound', 'pin', 'screen'];

// What the host sends, as native/src/ws.rs and stream/flv.rs say: a binary message's first byte tells its kind,
// and video goes in FLV, a header that begins with "F" and then tags of [type, size:3, time:3+1, stream:3,
// data, size again:4]. Video's tag type is its kind.
const PADDING = 0, POINTER = 7, SOUND = 8, VIDEO = 9, CLIPBOARD = 10, FILE = 11;
const FLV_SIGNATURE = 0x46, FLV_HEADER = 13, TAG_HEAD = 11, TAG_TAIL = 4;
// A video tag's codec, in its first byte's low four bits: H.264, or HEVC (stream/flv.rs).
const AVC = 7, HEVC = 12;
// Sound as audio.rs encodes it, and the range pointer positions are told in (screen.rs's POINTER_RANGE).
const SOUND_RATE = 48000, SOUND_CHANNELS = 2;
const POINTER_RANGE = 65535;
// The longest message the host reads (ws.rs), less room for the message's own wrapping.
const LONGEST_MESSAGE = 60000;

// A session with a machine (its name, and the address of its host): its connection and what ends it, its
// session to the host's UDP side where there is one, how many moves of the pointer were sent, and what the
// page keeps of it from one connection to the next. Each part is described where it is used. The machine knows
// its session.
const newSession = machine => machine.session = ({
  machine, socket: null, stop: null, path: null, moves: 0, retryUntil: 0, leaving: false, problems: [], ended: '',
  shape: null, sourceSize: canvas, clientWindow: null, windowsScale: undefined, clipboard: '', incoming: null,
  transfer: null, offer: [], failed: '', finished: null, landing: null, pacing: { quietest: Infinity, rate: 1e6, late: false },
});
let shown = newSession({ name: location.hostname.split('.')[0], address: location.origin });  // the session shown
const connected = () => document.body.classList.contains('connected');
// A device that is worked with fingers and has no pointer of its own gets the trackpad (see "Fingers" in input.js).
const TOUCH = matchMedia('(hover: none) and (pointer: coarse)').matches;
document.body.classList.toggle('touch', TOUCH);
const sendTo = (session, ...message) => session.socket?.readyState === WebSocket.OPEN && session.socket.send(JSON.stringify(message));
const send = (...message) => sendTo(shown, ...message);

// ---- Session ----

// A session that ends without being asked to is taken up again, a try a second for RETRY ms: the host may
// have restarted, or have handed over between the login screen and the desktop behind it: until a session's
// `retryUntil`, unless it is `leaving`.
const RETRY = 30000, RECONNECT = 1000;  // ms
const HIDDEN_LIFE = 60000;  // ms a session that is not shown is kept (see `me.hide`)
// What the host says is wrong with it: what keeps it from controlling its desktop (a session's `problems`, while
// that is so), and why it does not show its screen (`ended`, until it shows it again). Both stand at the menu's
// top, for the session shown.
function showProblems() {
  const { problems, ended, failed } = shown;
  const said = [...problems, ended, failed].filter(Boolean);
  $('amiss').textContent = said.join('\n');
  $('amiss').hidden = !said.length;
  document.body.classList.toggle('warned', said.length > 0);
}

const PING = 100;  // ms between pings
const STATUS = 50;  // ms between words to the host on how video over UDP fares

// With the size set to the client, the host makes its screen to this window: its size in CSS pixels and how
// many device pixels each has (a session's `clientWindow`). It is told at login, and again once a resize has
// settled. A Windows host says the scale it set (`windowsScale`).
const WINDOW_SETTLE = 300;
const windowSize = () => [innerWidth, innerHeight, devicePixelRatio];
let resizing;
function resizeWindow() {
  const me = shown;
  if (!me.clientWindow) return;
  clearTimeout(resizing);
  resizing = setTimeout(() => {
    const next = windowSize();
    if (next.some((value, i) => value !== me.clientWindow[i])) sendTo(me, 'window', me.clientWindow = next);
  }, WINDOW_SETTLE);
}
addEventListener('resize', resizeWindow);

// Opens a session's connection with the current settings, replacing any existing one.
function connect(me = shown) {
  me.stop?.();
  pointerAt = null;
  Object.assign(me, { sourceSize: canvas, clientWindow: null, windowsScale: undefined, screens: null, leaving: false, live: false, hidden: false });
  document.body.classList.toggle('remote-cursor', settings.cursor.value === 'yes');
  const ws = me.socket = new WebSocket(new URL('/ws', me.machine.address.replace(/^http/, 'ws')));
  const send = (...message) => sendTo(me, ...message);
  // A decoder that gave up on what the host can leave out is asked again without it; one that gave up on
  // plain H.264 has nothing left to ask for.
  let undecoded = false;
  const player = () => videoPlayer(onHevc => {
    if (onHevc) decodesHevc = Promise.resolve(false);
    else undecoded = true;
    ws.close();
  });
  let video = player(), sound = soundPlayer();
  // `me.live`: whether the stream has begun, which is what shows that the login was accepted.
  let greeted = false;  // whether the login was sent, which has to be the first message
  let bytes = 0, received = 0, roundTrip = 0;  // `received` counts all that arrived
  let host = { encode: 0, send: 0, kbps: 0, heldBack: false };  // what the host reports once a second
  // Video comes over the WebSocket until the host is reached over UDP, and from then on as datagrams. When it
  // changes its way it begins anew, with a piece that says how to decode: `awaited` while that is still to
  // come on the WebSocket.
  let byUdp = false, awaited = false, viaUdp = false;  // `viaUdp`: video came over UDP once
  const joiner = pieceJoiner(piece => { byUdp = viaUdp = true; show(piece); }, () => me.path?.say(...joiner.status()));
  // A hidden page is let run so seldom that its word would be stale: it says nothing, and the host goes back
  // to the WebSocket until it is seen again. So does a session that is not shown.
  const unseen = () => document.hidden || me.hidden;
  const status = setInterval(() => unseen() || me.path?.say(...joiner.status()), STATUS);
  // Sound over UDP: a datagram is 8, the packet's number (4 bytes), its length (2), the packet, and the packet
  // before it once more, which is played first where its own datagram got lost.
  let heard = -1;
  function hear(datagram) {
    const view = new DataView(datagram.buffer, datagram.byteOffset), number = view.getUint32(1), length = view.getUint16(5);
    if (number <= heard) return;  // came late
    if (number > heard + 1 && datagram.length > 7 + length) sound?.play(datagram.subarray(7 + length));
    heard = number;
    sound?.play(datagram.subarray(7, 7 + length));
  }
  function show(piece) {
    if (me.hidden) return;
    if (!me.live) {
      me.live = true;
      me.retryUntil = 0;
      me.ended = '';
      showProblems();
      document.body.classList.remove('waiting');
      // Kept in this browser so the next visit only needs a click. Anyone using this browser profile can read it.
      Object.assign(keptOf(me.machine), { password: login.password.value, used: Date.now() });
      keep();
      setConnected(true);
      // A phone asks before the page reads its clipboard: not as the session starts, over the picture, but
      // when the page is come back to, as after copying in another app.
      if (!TOUCH) offerClipboard();
    }
    video.feed(piece);
  }
  // Not shown, the session neither decodes nor plays, and ends after HIDDEN_LIFE ms. Shown again, it goes on
  // from a piece that says how to decode, which is asked for over UDP as when one is lost; where video never
  // came over UDP there is no asking for one, and the session begins anew.
  me.hide = () => {
    me.hidden = true;
    video.close();
    sound?.close();
    me.ending = setTimeout(() => { me.leaving = true; end(); showMachines(); }, HIDDEN_LIFE);
  };
  me.resume = () => {
    if (!viaUdp) return connect(me);
    clearTimeout(me.ending);
    [me.hidden, awaited, video, sound] = [false, true, player(), soundPlayer()];
    joiner.again();
  };

  // The host sends each ping back ahead of any waiting video, so the time it took is close to the network's
  // round trip. A ping also tells the host the last round trip and how much has arrived, which it sets the
  // bitrate by; a hidden page is served late and says neither.
  let pixelRatio = devicePixelRatio;
  const ping = setInterval(() => {
    // Moving to another monitor can change pixel density without a window resize event.
    if (pixelRatio !== devicePixelRatio) {
      pixelRatio = devicePixelRatio;
      showPointer();
      resizeWindow();
    }
    if (greeted) send('ping', performance.now(), ...(unseen() ? [0, 0] : [Math.round(roundTrip), received]));
  }, PING);
  let reported = performance.now();
  const report = setInterval(() => {
    const now = performance.now(), elapsed = now - reported;
    const kbps = bytes * 8 / elapsed;
    reported = now;
    bytes = 0;
    const { frames, decode } = video.measure();
    if (!me.live || me.hidden || !host.kbps) return;
    if (frames) send('decode', Math.round(decode * 1000));  // µs: the host weighs colour detail by it too
    showStatistics(Math.round(frames * 1000 / elapsed), { encode: host.encode, send: host.send, network: roundTrip / 2, decode }, kbps, host.kbps, host.heldBack, byUdp ? 'UDP' : 'TCP');
  }, 1000);

  // What the host says in text messages, which are [kind, ...values], and what it sends besides video.
  const told = {
    size(width, height) { me.sourceSize = { width, height }; place(); },
    scale(percent) { me.windowsScale = percent; },
    // A newer version of the host than the one that runs, and whether that one installs it by itself.
    update: showNewer,
    problems(list) { me.problems = list; showProblems(); },
    ended(reason) { me.ended = `The host does not show its screen: ${reason}`; showProblems(); },
    ping(sent) {
      const { pacing } = me;
      roundTrip = performance.now() - sent;
      pacing.quietest = Math.min(pacing.quietest, roundTrip);
      const late = roundTrip > pacing.quietest + UPLOAD_DELAY;
      if (!late) pacing.rate *= 1.25;
      else if (pacing.late) pacing.rate = Math.max(UPLOAD_LEAST, pacing.rate * UPLOAD_CUT);
      pacing.late = late;
    },
    stats(encode, send, kbps, heldBack) { host = { encode, send, kbps, heldBack }; },
    // Files copied on the host, which may be downloaded; the header of one coming down; one saved on the host
    // from an upload; and why an upload or download stopped.
    files(list) { me.offer = list; showTransfer(); },
    file: header => fileComing(me, header),
    saved({ folder, index, count }) {
      if (!me.transfer || me.transfer.down) return;
      me.transfer.index = index + 1;
      if (index + 1 === count) stopTransfer(me, '', `Uploaded to ${folder}`);
    },
    'file-failed'(reason) { stopTransfer(me, stopped(me, reason)); },
    clipboard(clip) {
      if (me !== shown) return;  // the clipboard follows the machine shown
      if (typeof clip === 'string') navigator.clipboard.writeText(me.clipboard = clip).then(() => noteClipboard(`from ${me.machine.name}`, 'text', characters(clip)), () => {});
      else if (clip.type === PNG) me.incoming = { size: clip.size, pieces: [], got: 0 };
    },
    screens(...screens) {
      me.screens = screens;
      if (me === shown) showScreens(...screens);
    },
    // Where to reach the host's UDP side, and the token that says there which session this is.
    udp(port, fingerprint, token) {
      me.path?.close();
      me.path = datagramPath(new URL(me.machine.address).hostname, port, fingerprint, token, datagram => {
        if (datagram[0] === SOUND) return hear(datagram);
        if (datagram[0] !== VIDEO) return;  // padding is only there to show the host what the link carries
        bytes += datagram.length;
        joiner.take(datagram);
      }, () => send('udp'));
    },
    // Video is back on the WebSocket ("tcp"); over UDP it would go on with piece `next`.
    path(next) { [byUdp, awaited] = [false, true]; joiner.restart(next); },
  };
  const carried = {
    [SOUND](data) { sound?.play(new Uint8Array(data, 1)); },
    [PADDING]() {},  // only there to show the host what the link carries
    [FILE]: data => pieceArrived(me, data),
    [CLIPBOARD](data) {
      const { incoming } = me;
      if (!incoming) return;
      incoming.pieces.push(new Uint8Array(data, 1));
      incoming.got += data.byteLength - 1;
      if (incoming.got < incoming.size) return;
      if (incoming.got === incoming.size) writeImage(new Blob(incoming.pieces, { type: PNG }));
      me.incoming = null;
    },
    [POINTER](data) {
      const view = new DataView(data), [width, height, x, y] = [1, 3, 5, 7].map(at => view.getUint16(at));
      // A shape of no size: the host has no pointer for this page to draw, as it is hidden or in the picture.
      if (me === shown) document.body.classList.toggle('remote-cursor', !width);
      if (!width) return;
      me.shape = { width, height, x, y, image: new ImageData(new Uint8ClampedArray(data.slice(9)), width, height) };
      showPointer();
    },
  };
  ws.binaryType = 'arraybuffer';
  ws.onopen = async () => {
    const hevc = await decodesHevc;
    if (ws.readyState !== WebSocket.OPEN) return;
    const hello = {
      password: login.password.value, window: windowSize(), hevc,
      // The display's longer side in device pixels: the host sends no larger a picture than it shows.
      display: Math.round(Math.max(screen.width, screen.height) * devicePixelRatio),
      ...Object.fromEntries(new FormData(settings)),
    };
    if (!unpacker) hello.chroma = REDUCED;
    if (hello.size === 'client') me.clientWindow = hello.window;
    ws.send(JSON.stringify(hello));
    greeted = true;
    told.problems([]);
  };
  ws.onmessage = event => {
    received += event.data.byteLength ?? event.data.length;
    if (typeof event.data === 'string') {
      const [kind, ...values] = JSON.parse(event.data);
      if (Object.hasOwn(told, kind)) told[kind](...values);
      return;
    }
    const piece = new Uint8Array(event.data), kind = piece[0];
    if (Object.hasOwn(carried, kind)) return carried[kind](event.data);
    if (byUdp || awaited && !begins(piece)) return;
    awaited = false;
    bytes += piece.byteLength;
    show(piece);
  };
  // Closing can take a while on a congested link, so a replaced session is silenced at once rather than in onclose.
  const end = me.stop = () => {
    clearTimeout(me.ending);
    me.live = false;
    if (me === shown) clearTimeout(resizing);
    clearInterval(ping);
    clearInterval(report);
    clearInterval(status);
    me.path?.close();
    me.path = null;
    joiner.close();
    me.shape = null;
    showPointer();
    // A transfer stops with the session; on the host the half-written file is removed.
    dropLanding(me);
    me.offer = [];
    if (me.transfer) stopTransfer(me, stopped(me, 'the connection ended'));
    else showTransfer();
    ws.onmessage = null;
    ws.close();
    video.close();
    sound?.close();
  };
  ws.onclose = () => {
    if (ws !== me.socket) return;  // connect() already ended this session
    const live = me.live;
    end();
    if (me !== shown) return showMachines();  // taken up again once it is shown
    held.clear();
    if (live && !me.leaving) me.retryUntil = performance.now() + RETRY;
    if (!me.leaving && !undecoded && performance.now() < me.retryUntil) {
      $('pill-text').textContent = 'Reconnecting';
      document.body.classList.add('waiting');
      showRetrying(me.retryUntil - RETRY);
      return setTimeout(() => ws === me.socket && !me.leaving && connect(me), RECONNECT);
    }
    me.retryUntil = 0;
    // A session that never came to be was refused, unless it was left while a try was still under way or the
    // host said why it has no picture to show.
    const refused = !live && !me.leaving && !me.ended;
    if (refused) {
      delete keptOf(me.machine).password;
      keep();
    }
    // What the host said is wrong with it stays under the login, all of it.
    const said = [me.ended, ...me.problems].filter(Boolean).join('\n');
    const problem = undecoded ? 'This browser cannot decode the video.' : refused ? 'Could not connect. Is the password right?' : said || 'Disconnected';
    [me.problems, me.ended] = [[], ''];
    showProblems();
    setConnected(false, problem, !!said);
    if (document.fullscreenElement) document.exitFullscreen();
  };
}
