// Video over UDP: datagrams with spares against loss, put back together into the stream's pieces, and the
// WebTransport session they come over.

// Where the host has a UDP side, video comes as datagrams, which do not wait behind a lost one as everything
// on the WebSocket does. The host cuts each piece of the stream into shards of equal length, in blocks of k,
// and adds m spares to each block (see fec.rs in the host); any k of a block's k + m datagrams give it back.
// A datagram is: 9, the piece's number (4 bytes), its length (3), how many of the piece's shards come before
// this block (2), k, m, which of the block's k + m this is, then the shard.
const HEAD = 13, NOTHING = 0xFFFFFFFF;
// Datagrams to the host, as quic.rs reads them: the token, a kind, and 8 bytes for what that kind tells.
const TOKEN_LENGTH = 16, STATUS_KIND = 0, MOVE_KIND = 1, DATAGRAM_LENGTH = TOKEN_LENGTH + 1 + 8;

// The spares are sums of the shards, each times a factor, calculated byte by byte in the field of 256 elements,
// where adding is exclusive or and multiplying goes by logarithms.
const POWER = new Uint8Array(510), LOGARITHM = new Uint8Array(256);
for (let exponent = 0, value = 1; exponent < 510; exponent++) {
  POWER[exponent] = value;
  if (exponent < 255) LOGARITHM[value] = exponent;
  value <<= 1;
  if (value > 255) value ^= 0x11D;
}
const times = (a, b) => a && b ? POWER[LOGARITHM[a] + LOGARITHM[b]] : 0;
const inverse = a => POWER[255 - LOGARITHM[a]];
const factor = (spare, shard) => inverse(shard ^ (255 - spare));
function add(to, from, by) {  // adds `by` times `from` to `to`
  const shift = LOGARITHM[by];
  if (by) for (let i = 0; i < to.length; i++) if (from[i]) to[i] ^= POWER[LOGARITHM[from[i]] + shift];
}

// Fills in the shards missing among a block's first k, given at least k of all its datagrams. Each spare, less
// what the shards that are there add to it, is a sum of the missing ones: as many equations as unknowns, solved
// by elimination.
function rebuild(shards, k) {
  const missing = [], spares = [];
  for (let index = 0; index < k; index++) if (!shards[index]) missing.push(index);
  for (let index = k; index < shards.length && spares.length < missing.length; index++) if (shards[index]) spares.push(index - k);
  const sums = spares.map(spare => {
    const sum = shards[k + spare].slice();
    for (let index = 0; index < k; index++) if (shards[index]) add(sum, shards[index], factor(spare, index));
    return sum;
  });
  const factors = spares.map(spare => Uint8Array.from(missing, index => factor(spare, index)));
  for (let column = 0; column < missing.length; column++) {
    const pivot = factors.findIndex((row, at) => at >= column && row[column]);
    [factors[column], factors[pivot]] = [factors[pivot], factors[column]];
    [sums[column], sums[pivot]] = [sums[pivot], sums[column]];
    const scale = inverse(factors[column][column]);
    factors[column] = factors[column].map(value => times(value, scale));
    sums[column] = sums[column].map(value => times(value, scale));
    for (let row = 0; row < missing.length; row++) {
      const by = factors[row][column];
      if (row === column || !by) continue;
      add(factors[row], factors[column], by);
      add(sums[row], sums[column], by);
    }
  }
  missing.forEach((index, at) => shards[index] = sums[at]);
}

// Whether a piece of the stream says how to decode what follows, which is where a decoder can begin.
const begins = piece => piece[0] === VIDEO && piece[12] === 0;
// The piece after which a frame goes on that leaves out the frames since, in the data tag before it
// (stream/flv.rs); null for any other piece.
const DATA = 18;
const after = piece => piece[0] === DATA ? new DataView(piece.buffer, piece.byteOffset).getUint32(TAG_HEAD) : null;

// Puts pieces back together from their datagrams and hands them to `use` in order. When a piece cannot be had,
// those after it are of no use either: `ask` is called for the host to be told, which then sends a frame to
// go on with, and the stream goes on from the next piece that says how to decode, or that goes on after a
// piece that was used since the decoder last began. A piece counts as lost when one after it is under way and
// it is still not whole GRACE ms later.
const GRACE = 8, MOST_OPEN = 512;
function pieceJoiner(use, ask) {
  const open = new Map();  // by number: the pieces under way and those whole but not yet due
  let due = null;          // the number of the piece to hand on next; null until the stream has begun
  let from = 0;            // pieces before this one are from a way the video has left since
  let used = NOTHING, missing = NOTHING, timer = 0, newest = 0;
  let base = null, skipped = [];  // where the decoder last began, and the stretches of pieces passed over since
  const has = number => number >= base && number <= used && !skipped.some(([first, end]) => number >= first && number < end);
  const starts = bytes => begins(bytes) || (missing !== NOTHING && base !== null && after(bytes) !== null && has(after(bytes)));
  function lose() {
    [timer, missing] = [0, due];
    ask();
    advance();
  }
  function advance() {
    if (due === null || missing !== NOTHING) {
      const whole = [...open].filter(([, piece]) => piece.bytes);
      const start = whole.filter(([, piece]) => starts(piece.bytes)).map(([number]) => number).sort((a, b) => a - b)[0];
      if (start === undefined) return whole.forEach(([number]) => open.delete(number));
      if (begins(open.get(start).bytes)) [base, skipped] = [start, []];
      else if (skipped.push([missing, start]) > MOST_OPEN) skipped.shift();  // the host names none that old
      [due, missing] = [start, NOTHING];
    }
    for (let piece; (piece = open.get(due))?.bytes; due++) {
      open.delete(due);
      used = due;
      use(piece.bytes);
    }
    for (const number of open.keys()) if (number < due) open.delete(number);
    clearTimeout(timer);
    timer = [...open.keys()].some(number => number > due) ? setTimeout(lose, GRACE) : 0;
  }
  return {
    take(datagram) {
      const view = new DataView(datagram.buffer, datagram.byteOffset);
      const number = view.getUint32(1), length = view.getUint32(4) & 0xFFFFFF, before = view.getUint16(8);
      const k = datagram[10], index = datagram[12], size = datagram.length - HEAD;
      newest = Math.max(newest, number);
      if (number < from || number < (missing !== NOTHING ? missing : due ?? 0)) return;
      if (open.size > MOST_OPEN) open.clear();
      let piece = open.get(number);
      if (!piece) open.set(number, piece = { blocks: new Map(), shards: 0, data: new Uint8Array(Math.max(1, Math.ceil(length / size)) * size) });
      if (due !== null && missing === NOTHING && number > due && !timer) timer = setTimeout(lose, GRACE);
      if (piece.bytes) return;
      let block = piece.blocks.get(before);
      if (!block) piece.blocks.set(before, block = { shards: [], have: 0 });
      if (!block.shards || block.shards[index]) return;
      block.shards[index] = datagram.subarray(HEAD);
      if (++block.have < k) return;
      rebuild(block.shards, k);
      for (let shard = 0; shard < k; shard++) piece.data.set(block.shards[shard], (before + shard) * size);
      block.shards = null;  // whole
      piece.shards += k;
      if (piece.shards * size < length) return;
      piece.bytes = piece.data.subarray(0, length);
      advance();
    },
    // The video has gone another way and comes back, if it does, with piece `number`.
    restart(number) {
      clearTimeout(timer);
      open.clear();
      [from, due, missing, timer] = [number, null, NOTHING, 0];
    },
    // The decoder begins anew, as when a hidden session is shown again: it has nothing to go on from, and what
    // comes next is missing, which the host is told as when a piece is lost.
    again() {
      clearTimeout(timer);
      open.clear();
      [due, base, used, missing, timer] = [null, null, NOTHING, newest + 1, 0];
      ask();
    },
    // The last piece handed on and the first that is missing, as the host wants to know them.
    status: () => [used, missing],
    close: () => clearTimeout(timer),
  };
}

// The session to the host's UDP side: a WebTransport session, which the host's certificate is good for by its
// fingerprint alone. Datagrams that arrive go to `take`. Where the browser or the network will not have it,
// nothing arrives and video stays on the WebSocket; AGAIN ms after it failed or ended, `failed` is called, for
// the host to be asked how to reach it now: its certificate is renewed every day.
const AGAIN = 3000;
function datagramPath(host, port, fingerprint, token, take, failed) {
  if (!window.WebTransport) return null;
  const bytes = hex => Uint8Array.from(hex.match(/../g), pair => parseInt(pair, 16));
  let transport, writer, closed = false, timer = 0;
  const who = bytes(token);
  (async () => {
    try {
      const pinned = { serverCertificateHashes: [{ algorithm: 'sha-256', value: bytes(fingerprint) }] };
      transport = new WebTransport(`https://${host}:${port}/`, pinned);
      await transport.ready;
      transport.datagrams.incomingHighWaterMark = 4096;  // a frame's datagrams arrive together, and none is to be dropped
      writer = transport.datagrams.writable.getWriter();
      for (const reader = transport.datagrams.readable.getReader(); ;) {
        const { value, done } = await reader.read();
        if (done) break;
        take(value);
      }
    } catch {}
    writer = null;
    if (!closed) timer = setTimeout(failed, AGAIN);
  })();
  // What goes to the host (quic.rs) begins with the token, which says who this is, and a byte for what follows;
  // `fill` writes the rest.
  const write = (kind, fill) => {
    const message = new Uint8Array(DATAGRAM_LENGTH);
    message.set(who);
    message[TOKEN_LENGTH] = kind;
    fill(new DataView(message.buffer, TOKEN_LENGTH + 1));
    writer?.write(message).catch(() => {});
  };
  return {
    // How the video fares: the last piece used and the first missing.
    say: (used, missing) => write(STATUS_KIND, view => { view.setUint32(0, used); view.setUint32(4, missing); }),
    // Where the pointer goes: the count of this move, then x and y.
    move: (count, x, y) => write(MOVE_KIND, view => { view.setUint32(0, count); view.setUint16(4, x); view.setUint16(6, y); }),
    close() {
      closed = true;
      clearTimeout(timer);
      try { transport?.close(); } catch {}
    },
  };
}
