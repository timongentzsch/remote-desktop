// Runs off the page's own thread, after shared.js: receives the datagrams, puts the stream's pieces together and
// decodes them. The page and it talk in messages, whose `t` says what they are.

let transport, writer, closed = false, timer = 0, identity, moveBuf, statusBuf, scrollBuf, relBuf, padBuf;
let vdec = null, vActive = false, vSubmitted = [], vCodec = AVC, vChroma = 0, vErrors = 0;
const hasVDec = typeof VideoDecoder === 'function' && typeof EncodedVideoChunk === 'function';
const resetVDec = (askRefresh = false) => {
  vActive = false;
  vSubmitted.length = 0;
  if (vdec && vdec.state !== 'closed') { try { vdec.close(); } catch {} }
  vdec = null;
  if (askRefresh && !closed) postMessage({ t: 'vr' });
};
const ensureVDec = () => {
  if (vdec) return vdec;
  vdec = new VideoDecoder({
    output(frame) {
      vErrors = 0;
      const entry = vSubmitted.shift();
      if (!entry || closed) { frame.close(); return; }
      const d = performance.now() - entry.t;
      postMessage({ t: 'vf', f: frame, m: entry.m, d, c: entry.c }, [frame]);
    },
    error() {
      if (++vErrors < MAX_DECODE_ERRORS) resetVDec(true);
      else {
        resetVDec();
        if (!closed) postMessage({ t: 've', hevc: vCodec === HEVC ? 'hevc' : vCodec === AV1 ? 'av1' : false });
      }
    },
  });
  return vdec;
};
const feedWorker = bytes => {
  if (!hasVDec) return false;
  let at = bytes[0] === FLV_SIGNATURE ? FLV_HEADER : 0;
  if (bytes[at] !== VIDEO && bytes[at] !== DATA) return false;
  let handled = false;
  while (at + TAG_HEAD <= bytes.length) {
    const size = read24(bytes, at + 1);
    const end = at + TAG_HEAD + size;
    if (end > bytes.length) break;
    if (bytes[at] === VIDEO) {
      const data = bytes.subarray(at + TAG_HEAD, end);
      if (data[1] === 0) {
        if (data[2] === 1) { resetVDec(); return false; } // stacked 4:4:4 stays on main thread GL unpack
        try {
          const record = data.subarray(VIDEO_HEAD);
          vCodec = data[0] & 0x0F;
          vChroma = data[2];
          const d = ensureVDec();
          if (d.state === 'configured') d.reset();
          vSubmitted.length = 0;
          vErrors = 0;
          d.configure({
            codec: vCodec === HEVC ? hevcCodec(record) : vCodec === AV1 ? av1Codec(record) : 'avc1.' + [...record.subarray(1, 4)].map(b => b.toString(16).padStart(2, '0')).join(''),
            description: record,
            optimizeForLatency: true,
            colorSpace: { primaries: 'bt709', transfer: 'iec61966-2-1', matrix: 'bt709', fullRange: true },
          });
          vActive = true;
          postMessage({ t: 'vc', c: data[2] });
          handled = true;
        } catch { resetVDec(); return false; }
      } else {
        if (!vActive || !vdec || vdec.state !== 'configured') return false;
        const now = performance.now();
        if (vSubmitted.length >= DECODE_BACKLOG || (vSubmitted.length && now - vSubmitted[0].t > DECODE_LIMIT)) {
          resetVDec(true);
          return true;
        }
        vSubmitted.push({ t: now, m: read24(bytes, at + 8), c: vChroma });
        try {
          vdec.decode(new EncodedVideoChunk({
            type: data[0] >> 4 === 1 ? 'key' : 'delta',
            timestamp: (bytes[at + 7] * (MASK24 + 1) + read24(bytes, at + 4)) * 1000,
            data: data.subarray(VIDEO_HEAD),
          }));
          handled = true;
        } catch {
          resetVDec(true);
          return true;
        }
      }
    }
    at = end + TAG_TAIL;
  }
  return handled;
};
const write = (buf, kind, first, second) => {
  if (!writer || closed) return;
  buf[TOKEN_LENGTH] = kind;
  buf[TOKEN_LENGTH + 1] = first >>> 24; buf[TOKEN_LENGTH + 2] = first >>> 16;
  buf[TOKEN_LENGTH + 3] = first >>> 8;  buf[TOKEN_LENGTH + 4] = first;
  buf[TOKEN_LENGTH + 5] = second >>> 24; buf[TOKEN_LENGTH + 6] = second >>> 16;
  buf[TOKEN_LENGTH + 7] = second >>> 8;  buf[TOKEN_LENGTH + 8] = second;
  writer.write(buf).catch(() => {});
};
const joiner = pieceJoiner(bytes => {
  if (feedWorker(bytes)) return;
  const copy = bytes.slice();
  postMessage({ t: 'v', b: copy.buffer }, [copy.buffer]);
}, () => {
  const [u, m] = joiner.status();
  write(statusBuf, STATUS_KIND, u, m);
});
onmessage = async ({ data }) => {
  if (data.t === 'open') {
    const bytes = hex => Uint8Array.from(hex.match(/../g), p => parseInt(p, 16));
    identity = bytes(data.token);
    moveBuf = new Uint8Array(DATAGRAM_LENGTH); moveBuf.set(identity);
    statusBuf = new Uint8Array(DATAGRAM_LENGTH); statusBuf.set(identity);
    scrollBuf = new Uint8Array(DATAGRAM_LENGTH); scrollBuf.set(identity);
    relBuf = new Uint8Array(DATAGRAM_LENGTH); relBuf.set(identity);
    padBuf = new Uint8Array(DATAGRAM_LENGTH); padBuf.set(identity);
    try {
      if (typeof WebTransport === 'undefined') throw Error();
      const url = 'https://' + data.host + ':' + data.port + '/';
      const hashes = [{ algorithm: 'sha-256', value: bytes(data.fp) }];
      try {
        transport = new WebTransport(url, { serverCertificateHashes: hashes, congestionControl: 'low-latency' });
      } catch {
        transport = new WebTransport(url, { serverCertificateHashes: hashes });
      }
      const ready = await Promise.race([transport.ready.then(() => true), transport.closed.then(() => false)]);
      if (closed || !ready) throw Error();
      const d = transport.datagrams;
      if ('incomingMaxBufferedDatagrams' in d) d.incomingMaxBufferedDatagrams = DATAGRAM_BACKLOG;
      else d.incomingHighWaterMark = DATAGRAM_BACKLOG;
      writer = (d.createWritable?.() ?? d.writable).getWriter();
      for (const reader = d.readable.getReader(); ;) {
        const { value, done } = await reader.read();
        if (closed || done) break;
        if (value[0] === SOUND) {
          const copy = value.slice();
          postMessage({ t: 'a', b: copy.buffer }, [copy.buffer]);
        } else if (value[0] === VIDEO) {
          postMessage({ t: 'b', n: value.length });
          joiner.take(value);
        }
      }
    } catch {}
    writer = null;
    if (!closed) {
      try { transport?.close(); } catch {}
      timer = setTimeout(() => postMessage({ t: 'f' }), AGAIN);
    }
  } else if (data.t === 's') {
    const [u, m] = joiner.status();
    write(statusBuf, STATUS_KIND, u, m);
  } else if (data.t === 'm') {
    write(moveBuf, data.k, data.c, data.p);
  } else if (data.t === 'sc') {
    write(scrollBuf, SCROLL_KIND, data.h, data.v);
  } else if (data.t === 'rl') {
    write(relBuf, REL_KIND, data.x, data.y);
  } else if (data.t === 'gp') {
    if (writer && !closed) {
      padBuf[TOKEN_LENGTH] = GAMEPAD_KIND;
      padBuf[TOKEN_LENGTH + 1] = (data.b >>> 8) & 0xFF;
      padBuf[TOKEN_LENGTH + 2] = data.b & 0xFF;
      padBuf[TOKEN_LENGTH + 3] = data.a[0] & 0xFF;
      padBuf[TOKEN_LENGTH + 4] = data.a[1] & 0xFF;
      padBuf[TOKEN_LENGTH + 5] = data.a[2] & 0xFF;
      padBuf[TOKEN_LENGTH + 6] = data.a[3] & 0xFF;
      padBuf[TOKEN_LENGTH + 7] = data.tr[0] & 0xFF;
      padBuf[TOKEN_LENGTH + 8] = data.tr[1] & 0xFF;
      writer.write(padBuf).catch(() => {});
    }
  } else if (data.t === 'r') {
    resetVDec();
    joiner.restart(data.n);
  } else if (data.t === 'c') {
    closed = true;
    clearTimeout(timer);
    resetVDec();
    joiner.close();
    try { transport?.close(); } catch {}
  }
};
