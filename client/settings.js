const $ = id => document.getElementById(id);
const canvas = document.querySelector('canvas'), login = $('login'), settings = $('settings');
// A device that is worked with fingers and has no pointer of its own gets the trackpad (see "Fingers").
const TOUCH = matchMedia('(hover: none) and (pointer: coarse)').matches;

// The settings besides mode and screen, by the part of the menu they stand in. A choice is the value, which the
// host or this script knows, and its words; the first is the default. One that `restarts` needs a new session.
const SETTINGS = {
  everyday: [
    { name: 'size', label: 'Desktop size', restarts: true, help: 'The picture pauses briefly while this changes.', choices: [['auto', 'Automatic'],
      ...(TOUCH ? [['compact', 'Compact'], ['host', 'Same as host']] : [['host', 'Same as host'], ['client', 'Fit my window']])] },
    { name: 'sound', label: 'Sound', choices: [['on', 'On'], ['off', 'Off']] },
  ],
  picture: [
    { name: 'bitrate', label: 'Data limit', choices: [['', 'Automatic'], ...[2, 5, 10, 20, 40].map(rate => [rate * 1000, `${rate} Mbit/s`])] },
    { name: 'fps', label: 'Frame rate', restarts: true, help: 'Up to what the host’s screen and encoder manage.', choices: [60, 90, 120, 144, 30, 15].map(rate => [rate, `${rate} fps`]) },
    { name: 'chroma', label: 'Colour detail', restarts: true, help: 'Full keeps thin coloured text crisp, for more data.', choices: [['auto', 'Automatic'], ['444', 'Full'], ['420', 'Reduced']] },
    { name: 'sharpness', label: 'Sharpening', choices: [['auto', 'Automatic'], ['off', 'Off'], ['subtle', 'Subtle'], ['crisp', 'Crisp']] },
    { name: 'codec', label: 'Video format', restarts: true, help: 'Change it only if the picture fails.', choices: [['auto', 'Automatic'], ['av1', 'AV1'], ['hevc', 'HEVC'], ['h264', 'H.264']] },
    { name: 'depth', label: 'Colour depth', restarts: true, help: '10-bit smooths gradients.', choices: [['auto', 'Automatic'], ['10', '10-bit'], ['8', '8-bit']] },
  ],
  mouse: [
    { name: 'cursor', label: 'Pointer drawn by', restarts: true, choices: [['auto', 'Automatic'], ['no', 'This device'], ['yes', 'The host']] },
  ],
  menu: [
    // A phone's menu stays above the trackpad, and its pill in sight.
    ...(TOUCH ? [] : [{ name: 'pin', label: 'Position', choices: [['bottom', 'Bottom'], ['top-left', 'Top left'], ['top-right', 'Top right'], ['bottom-left', 'Bottom left'], ['bottom-right', 'Bottom right']] }]),
    { name: 'numbers', label: 'Numbers on screen', help: TOUCH ? '' : 'Ctrl+Alt+S switches the detailed ones.',
      choices: [['near', TOUCH ? 'Short' : 'When near'], ...(TOUCH ? [] : [['always', 'Always']]), ['detailed', 'Detailed']] },
  ],
};
for (const [part, list] of Object.entries(SETTINGS)) {
  $(part).append(...list.map(({ name, label, help, restarts, choices }) => {
    const row = document.createElement('label'), words = document.createElement('span'), select = document.createElement('select');
    row.className = 'setting';
    words.textContent = label + (restarts && part !== 'everyday' ? ' *' : '');
    if (help) words.append(Object.assign(document.createElement('small'), { textContent: help }));
    select.name = name;
    select.append(...choices.map(([value, text]) => new Option(text, value)));
    row.append(words, select);
    return row;
  }));
}
const RESTARTS = Object.values(SETTINGS).flat().filter(setting => setting.restarts).map(setting => setting.name);
const SAVED = ['patience', 'screen', ...Object.values(SETTINGS).flat().map(setting => setting.name)];

// Sound as audio.rs encodes it, and the range pointer positions are told in (screen.rs's POINTER_RANGE).
const SOUND_RATE = 48000, SOUND_CHANNELS = 2;
const POINTER_RANGE = 65535;
const clamp = (value, low, high) => Math.min(high, Math.max(low, value));
// The longest message the host reads (ws.rs), capped to avoid upload head-of-line stalls behind large chunks.
const LONGEST_MESSAGE = 16384;

let socket, stop, greeted, udpReady = false;  // commands must follow the login, even while checking HEVC support
let path = null;    // its session to the host's UDP side, where there is one
let moves = 0;      // how many moves of the pointer were sent
const connected = () => document.body.classList.contains('connected');
document.body.classList.toggle('touch', TOUCH);
const SETTINGS_KEY = TOUCH ? 'touchSettings' : 'settings';
const utf8 = new TextEncoder();
const canSend = (way = socket) => greeted && way === socket && way.readyState === WebSocket.OPEN;
// A key goes over UDP as well, with its place among the messages that count (session/keys.rs in the host has the
// same list), so that the host does it in its turn whichever way is quicker.
const UNCOUNTED = ['ping', 'decode', 'display', 'move', 'refresh', 'udp'];
let sentCount = 0;
function sendTo(way, data) {
  sentCount++;
  way.send(data);
}
const send = (...message) => {
  if (!canSend()) return;
  if (UNCOUNTED.includes(message[0])) socket.send(JSON.stringify(message));
  else sendTo(socket, JSON.stringify(message));
};
