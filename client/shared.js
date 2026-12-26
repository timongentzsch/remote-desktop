// What the page and its worker (worker.js) both need: the stream's format, the codecs' names, and putting
// together what comes as datagrams.

// What the host sends, as native/src/ws.rs and stream/flv.rs say: a binary message's first byte tells its kind,
// and video goes in FLV, a header that begins with "F" and then tags of [type, size:3, time:3+1, stream:3,
// data, size again:4]. Video's tag type is its kind.
const PADDING = 0, POINTER = 7, SOUND = 8, VIDEO = 9, CLIPBOARD = 10, FILE = 11;
const FLV_SIGNATURE = 0x46, FLV_HEADER = 13, TAG_HEAD = 11, TAG_TAIL = 4, VIDEO_HEAD = 5;
const MASK24 = 0xFFFFFF;
const read16 = (bytes, at) => bytes[at] << 8 | bytes[at + 1];
const read24 = (bytes, at) => bytes[at] << 16 | bytes[at + 1] << 8 | bytes[at + 2];
const read32 = (bytes, at) => (bytes[at] << 24 | bytes[at + 1] << 16 | bytes[at + 2] << 8 | bytes[at + 3]) >>> 0;
// A video tag's codec, in its first byte's low four bits: H.264, HEVC, or AV1 (stream/flv.rs).
const AVC = 7, HEVC = 12, AV1 = 13;

const AV1_PROBE = 'av01.0.08M.08';
function av1Codec(record) {
  if (!record || record.length < 4) return AV1_PROBE;
  const profile = (record[1] >> 5) & 0x07;
  const level = (record[1] & 0x1F).toString().padStart(2, '0');
  const tier = record[2] & 0x80 ? 'H' : 'M';
  const high = record[2] & 0x40 ? 1 : 0;
  const twelve = record[2] & 0x20 ? 1 : 0;
  const depth = high ? (twelve ? '12' : '10') : '08';
  return `av01.${profile}.${level}${tier}.${depth}`;
}

// The codec string of an HEVC stream, from its hvcC record (stream/record.rs): the profile, the compatibility
// flags in reverse bit order, the tier and level, and the constraint flags without the zero bytes at their end.
function hevcCodec(record) {
  const space = ['', 'A', 'B', 'C'][record[1] >> 6], tier = record[1] & 0x20 ? 'H' : 'L', profile = record[1] & 0x1F;
  const compatibility = read32(record, 2);
  let reversed = 0;
  for (let bit = 0; bit < 32; bit++) reversed = (reversed << 1 | (compatibility >>> bit & 1)) >>> 0;
  const constraints = [...record.subarray(6, 12)];
  while (constraints.length && !constraints.at(-1)) constraints.pop();
  const hex = value => value.toString(16).toUpperCase();
  return [`hvc1.${space}${profile}`, hex(reversed), `${tier}${record[12]}`, ...constraints.map(hex)].join('.');
}

// How far the decoder may fall behind, in frames and ms, and how often it may fail in a row.
const DECODE_BACKLOG = 8, DECODE_LIMIT = 150, JITTER_SAMPLES = 8;
const MAX_DECODE_ERRORS = 3;

// Where the host has a UDP side, video comes as datagrams, which do not wait behind a lost one as everything
// on the WebSocket does. The host cuts each piece of the stream into shards of equal length, in blocks of k,
// and adds m spares to each block (see fec.rs in the host); any k of a block's k + m datagrams give it back.
// A datagram is: 9, the piece's number (4 bytes), its length (3), how many of the piece's shards come before
// this block (2), k, m, which of the block's k + m this is, then the shard.
// Paired repair uses the index high bit on the first spare. Row 64
// follows all ordinary spare rows, even when probing (see fec::pair).
const PAIRED = 0x80, EXTRA_ROW = 64;
const HEAD = 13, NOTHING = 0xFFFFFFFF, DATAGRAM_BACKLOG = 4096;
// Datagrams to the host, as quic.rs reads them: the token, a kind, and what that kind tells in words of 4 bytes.
const TOKEN_LENGTH = 16, STATUS_KIND = 0, SCROLL_KIND = 1, REL_KIND = 2, GAMEPAD_KIND = 3, FIRST_MOVE = 4;
const KEY_KIND = FIRST_MOVE;  // a key is known by its length
function toHost(token, kind, ...words) {
  const datagram = new Uint8Array(TOKEN_LENGTH + 1 + 4 * words.length), view = new DataView(datagram.buffer);
  datagram.set(token);
  datagram[TOKEN_LENGTH] = kind;
  words.forEach((word, i) => view.setUint32(TOKEN_LENGTH + 1 + 4 * i, word));
  return datagram;
}

const AGAIN = 3000;  // ms until a failed UDP session is tried anew

// The spares are sums of the shards, each times a factor, calculated byte by byte in the field of 256 elements,
// where adding is exclusive or. Build each product from the one at half its column, as in fec.rs.
const FIELD_SIZE = 256, POLYNOMIAL = 0x11D;
const products = Array.from({ length: FIELD_SIZE }, (_, a) => {
  const row = new Uint8Array(FIELD_SIZE);
  for (let b = 1; b < FIELD_SIZE; b++) {
    const twice = row[b >> 1] << 1;
    row[b] = twice ^ (twice >= FIELD_SIZE ? POLYNOMIAL : 0) ^ (b & 1 ? a : 0);
  }
  return row;
});
const inverses = products.map(row => row.indexOf(1));
const factor = (spare, shard) => inverses[shard ^ (FIELD_SIZE - 1 - spare)];
function add(to, from, by) {
  const len = to.length, tail = len & ~3;
  if (by === 1) {
    for (let i = 0; i < tail; i += 4) {
      to[i] ^= from[i]; to[i + 1] ^= from[i + 1]; to[i + 2] ^= from[i + 2]; to[i + 3] ^= from[i + 3];
    }
    for (let i = tail; i < len; i++) to[i] ^= from[i];
    return;
  }
  const table = products[by];
  for (let i = 0; i < tail; i += 4) {
    to[i] ^= table[from[i]]; to[i + 1] ^= table[from[i + 1]]; to[i + 2] ^= table[from[i + 2]]; to[i + 3] ^= table[from[i + 3]];
  }
  for (let i = tail; i < len; i++) to[i] ^= table[from[i]];
}

// Fills in the shards missing among a block's first k from the received spares. Each spare, less what the
// originals that are there add to it, is a sum of the missing ones: solved by elimination.
function rebuild(data, offset, size, k, seen, spares) {
  const missing = [];
  for (let i = 0; i < k; i++) if (!seen[i]) missing.push(i);
  const used = spares.length > missing.length ? spares.slice(0, missing.length) : spares;
  const sums = used.map(({ index, bytes }) => {
    const spare = index - k;
    for (let i = 0; i < k; i++) {
      if (seen[i]) add(bytes, data.subarray(offset + i * size, offset + (i + 1) * size), factor(spare, i));
    }
    return bytes;
  });
  const factors = used.map(({ index }) => Uint8Array.from(missing, i => factor(index - k, i)));
  for (let column = 0; column < missing.length; column++) {
    // Every square submatrix of this Cauchy matrix is invertible, including each leading minor.
    const pivot = factors[column][column], fcol = factors[column], scol = sums[column];
    if (pivot !== 1) {
      const scale = products[inverses[pivot]];
      for (let i = column; i < fcol.length; i++) fcol[i] = scale[fcol[i]];
      for (let i = 0; i < scol.length; i++) scol[i] = scale[scol[i]];
    }
    for (let row = 0; row < missing.length; row++) {
      const by = factors[row][column];
      if (row === column || !by) continue;
      add(factors[row], fcol, by);
      add(sums[row], scol, by);
    }
  }
  for (let i = 0; i < missing.length; i++) data.set(sums[i], offset + missing[i] * size);
}

// Whether a piece of the stream says how to decode what follows, which is where a decoder can begin.
const begins = piece => piece[0] === VIDEO && piece[TAG_HEAD + 1] === 0;
// The piece after which a frame goes on that leaves out the frames since, in the data tag before it
// (stream/flv.rs); null for any other piece.
const DATA = 18;
const after = piece => piece[0] === DATA ? read32(piece, TAG_HEAD) : null;

// Deliver in order. After a gap resume only at a configuration or a reference we still have.
// Allow more reordering on paths where later pieces routinely overtake earlier ones.
const MIN_GRACE = 4, MAX_GRACE = 48, GRACE_DECAY = .98, MOST_OPEN = 512;
function pieceJoiner(use, ask) {
  const open = new Map();  // by number: the pieces under way and those whole but not yet due
  let previous;            // last delivered single block, for a later shared spare
  let due = null;          // the number of the piece to hand on next; null until the stream has begun
  let from = 0;            // pieces before this one are from a way the video has left since
  let missing = NOTHING, timer = 0, grace = MIN_GRACE;
  // Match the host's bounded history. A decoder reset invalidates even in-order references.
  const references = new Set();
  const starts = bytes => begins(bytes) || (missing !== NOTHING && references.has(after(bytes)));
  function watchGap() {
    if (!timer && missing === NOTHING) timer = setTimeout(lose, grace);
  }
  function lose() {
    // Even before the first configuration, a later frame tells us where the gap starts.
    [timer, missing] = [0, due ?? from];
    advance();
    ask();
  }
  function advance() {
    // A late original or shared repair can win the race with a requested recovery frame: the request came too soon.
    const hasty = missing !== NOTHING && !!open.get(due)?.bytes;
    if (hasty) missing = NOTHING;
    if (due === null || missing !== NOTHING) {
      let start = Infinity;
      for (const [number, piece] of open) {
        if (piece.bytes && starts(piece.bytes)) start = Math.min(start, number);
      }
      // A complete frame may overtake its configuration or recovery point. Keep it in the bounded queue.
      if (!Number.isFinite(start)) return;
      [due, missing] = [start, NOTHING];
      for (const number of open.keys()) if (number < due) open.delete(number);
    }
    // A later piece finishing must never postpone the deadline for the same hole.
    if (!open.get(due)?.bytes) return;
    for (let piece; (piece = open.get(due))?.bytes; due++) {
      open.delete(due);
      if (begins(piece.bytes)) references.clear();
      if (references.size === MOST_OPEN) references.delete(references.values().next().value);
      references.add(due);
      previous = piece.k ? piece : undefined;
      use(piece.bytes);
    }
    grace = timer || hasty ? Math.min(MAX_GRACE, grace * 2) : Math.max(MIN_GRACE, grace * GRACE_DECAY);
    clearTimeout(timer);
    timer = 0;
    if (open.size > (open.has(due) ? 1 : 0)) watchGap();
  }
  function supply(piece, base, k, index, bytes) {
    let block = piece.blocks.get(base);
    if (!block) piece.blocks.set(base, block = { have: 0, seen: new Uint8Array(k), spares: null });
    if (!block.seen) return;
    if (index < k) {
      if (block.seen[index]) return;
      block.seen[index] = 1;
      piece.data.set(bytes, (base + index) * piece.size);
    } else {
      block.spares ??= [];
      if (block.spares.some(spare => spare.index === index)) return;
      block.spares.push({ index, bytes });
    }
    if (++block.have < k) return;
    if (block.spares) {
      rebuild(piece.data, base * piece.size, piece.size, k, block.seen, block.spares);
      block.spares = null;
    }
    block.seen = null;
    piece.shards += k;
    if (piece.shards * piece.size >= piece.length) piece.bytes = piece.data.subarray(0, piece.length);
  }
  // A shared spare can arrive before either piece, or after the newer one is
  // complete. Peel it only once, as soon as one side is known. Never extend grace.
  function repair(number) {
    const next = open.get(number);
    if (!next?.pair) return;
    const prior = number === due ? previous : open.get(number - 1);
    if (!prior?.k || prior.size > next.size || !!prior.bytes === !!next.bytes) return;
    const [known, target, row, index] = prior.bytes
      ? [prior, next, EXTRA_ROW, next.k]
      : [next, prior, 0, prior.k + EXTRA_ROW];
    // Keep even a partial repair. The other neighbour may supply a second missing row.
    const sum = next.pair, mask = sum.subarray(0, known.size);
    next.pair = null;
    for (let i = 0; i < known.k; i++) {
      add(mask, known.data.subarray(i * known.size, (i + 1) * known.size), factor(row, i));
    }
    supply(target, 0, target.k, index, sum.subarray(0, target.size));
    if (target.bytes) repair(target === next ? number + 1 : number - 1);
  }
  return {
    take(datagram) {
      const number = read32(datagram, 1), length = read24(datagram, 5), base = read16(datagram, 8);
      const k = datagram[10], index = datagram[12], size = datagram.length - HEAD;
      const expected = due ?? from;
      if (number < expected) return;
      if (open.size > MOST_OPEN) open.clear();
      if (number > expected) watchGap();
      let piece = open.get(number);
      if (piece?.bytes && !(index & PAIRED)) return;
      // A small update fits in the original datagram. Keep its view until the decoder takes it.
      if (index === 0 && size === length) {
        open.set(number, { bytes: datagram.subarray(HEAD) });
        return advance();
      }
      if (!piece) {
        const count = Math.max(1, Math.ceil(length / size));
        piece = { blocks: new Map(), shards: 0, size, length, data: new Uint8Array(count * size) };
        if (k === count && k > 1) piece.k = k;
        open.set(number, piece);
      }
      if (index & PAIRED) {
        if (!piece.k || index !== (PAIRED | piece.k) || piece.pair !== undefined) return;
        piece.pair = datagram.subarray(HEAD);
      } else {
        supply(piece, base, k, index, datagram.subarray(HEAD));
      }
      if (piece.k) {
        if (piece.pair) repair(number);
        if (open.size > 1) repair(number + 1);
      }
      if (piece.bytes || (piece.k && open.get(due)?.bytes)) advance();
    },
    // The video has gone another way and comes back, if it does, with piece `number`.
    restart(number) {
      clearTimeout(timer);
      open.clear();
      previous = undefined;
      references.clear();
      [from, due, missing, timer, grace] = [number, null, NOTHING, 0, MIN_GRACE];
    },
    // The last piece handed on and the first that is missing, as the host wants to know them.
    status: () => [due === null ? NOTHING : due - 1, missing],
    close: () => clearTimeout(timer),
  };
}
