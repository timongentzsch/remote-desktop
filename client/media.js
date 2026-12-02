// What the host's stream becomes here: video decoded and drawn, the remote pointer's shape, where the
// picture is placed on a phone, and sound.

// ---- Video ----

const context = canvas.getContext('2d', { alpha: false, desynchronized: true });  // skip compositor queueing where supported

// What this browser decodes besides plain H.264, asked of it as the stream's own codec string: HEVC, which the
// host sends where its GPU encodes it. A decoder that fails on it after all rules it out for the connections
// that follow. Full colour detail comes in plain 4:2:0 too, stacked (see `unpacker`); a browser without WebGL 2
// asks for it REDUCED.
const HEVC_PROBE = 'hvc1.1.6.L150.B0';
const REDUCED = '420';  // the colour detail every decoder takes, as the setting names it
// A browser without WebCodecs throws here, in the promise, and still reaches the login.
let decodesHevc = (async () => (await VideoDecoder.isConfigSupported({ codec: HEVC_PROBE, optimizeForLatency: true })).supported === true)().catch(() => false);

// The codec string of an HEVC stream, from its hvcC record (stream/record.rs): the profile, the compatibility
// flags in reverse bit order, the tier and level, and the constraint flags without the zero bytes at their end.
function hevcCodec(record) {
  const space = ['', 'A', 'B', 'C'][record[1] >> 6], tier = record[1] & 0x20 ? 'H' : 'L', profile = record[1] & 0x1F;
  const compatibility = (record[2] << 24 | record[3] << 16 | record[4] << 8 | record[5]) >>> 0;
  let reversed = 0;
  for (let bit = 0; bit < 32; bit++) reversed = (reversed << 1 | (compatibility >>> bit & 1)) >>> 0;
  const constraints = [...record.subarray(6, 12)];
  while (constraints.length && !constraints.at(-1)) constraints.pop();
  const hex = value => value.toString(16).toUpperCase();
  return [`hvc1.${space}${profile}`, hex(reversed), `${tier}${record[12]}`, ...constraints.map(hex)].join('.');
}

// Full colour detail comes as a 4:2:0 picture of twice the height (native/src/stream/convert.rs): the top half
// the ordinary picture with the colour of each 2x2 block's top left pixel, the bottom half the colour of the
// other three, its brightness plane in four tiles (U above V; the top right pixels' left, the bottom left
// pixels' right) and its colour planes the bottom right pixels'. A decoder hands over its picture's colour
// blended once it is drawn, so the planes are read as they are and put together again on the GPU, into a
// canvas that the picture is then drawn from. Takes `frame` (closing it) and draws it; says how long that took.
const unpacker = (() => {
  const surface = new OffscreenCanvas(2, 2), gl = surface.getContext('webgl2', { antialias: false, depth: false });
  if (!gl) return null;
  const compiled = (type, text) => {
    const shader = gl.createShader(type);
    gl.shaderSource(shader, text);
    gl.compileShader(shader);
    return shader;
  };
  const program = gl.createProgram();
  gl.attachShader(program, compiled(gl.VERTEX_SHADER, `#version 300 es
    void main() { gl_Position = vec4(vec2(gl_VertexID & 1, gl_VertexID >> 1) * 4.0 - 1.0, 0, 1); }`));
  // BT.709, full range, as the host converts (convert.rs). Rows count from the top, the canvas's from the bottom.
  gl.attachShader(program, compiled(gl.FRAGMENT_SHADER, `#version 300 es
    precision highp float;
    uniform sampler2D luma, chroma;  // R: W x 2H; RG: W/2 x H
    uniform ivec2 size;
    out vec4 colour;
    void main() {
      ivec2 at = ivec2(gl_FragCoord.x, float(size.y) - gl_FragCoord.y), block = at / 2, half_size = size / 2;
      vec2 uv;
      if ((at.x & 1) == (at.y & 1))
        uv = texelFetch(chroma, ivec2(block.x, block.y + (at.x & 1) * half_size.y), 0).rg;
      else {
        int column = block.x + (at.y & 1) * half_size.x;
        uv = vec2(texelFetch(luma, ivec2(column, size.y + block.y), 0).r,
                  texelFetch(luma, ivec2(column, size.y + half_size.y + block.y), 0).r);
      }
      float y = texelFetch(luma, at, 0).r, u = uv.x - 0.5, v = uv.y - 0.5;
      colour = vec4(y + 1.5748 * v, y - 0.1873 * u - 0.4681 * v, y + 1.8556 * u, 1.0);
    }`));
  gl.linkProgram(program);
  if (!gl.getProgramParameter(program, gl.LINK_STATUS)) return null;
  gl.useProgram(program);
  const textures = ['luma', 'chroma'].map((name, unit) => {
    const texture = gl.createTexture();
    gl.activeTexture(gl.TEXTURE0 + unit);
    gl.bindTexture(gl.TEXTURE_2D, texture);
    for (const parameter of [gl.TEXTURE_MIN_FILTER, gl.TEXTURE_MAG_FILTER]) gl.texParameteri(gl.TEXTURE_2D, parameter, gl.NEAREST);
    gl.uniform1i(gl.getUniformLocation(program, name), unit);
    return texture;
  });
  gl.pixelStorei(gl.UNPACK_ALIGNMENT, 1);
  let planes = new Uint8Array(0);
  return async (frame, draw) => {
    const started = performance.now(), [width, height] = [frame.displayWidth, frame.displayHeight / 2];
    // Planes as the decoder holds them: NV12 (UV interleaved), or I420 interleaved here.
    if (planes.length < frame.allocationSize()) planes = new Uint8Array(frame.allocationSize());
    const layout = await frame.copyTo(planes).finally(() => frame.close());
    if (surface.width !== width || surface.height !== height) {
      [surface.width, surface.height] = [width, height];
      gl.viewport(0, 0, width, height);
      gl.uniform2i(gl.getUniformLocation(program, 'size'), width, height);
    }
    const upload = (unit, format, inner, columns, rows, bytes, stride) => {
      gl.activeTexture(gl.TEXTURE0 + unit);
      gl.pixelStorei(gl.UNPACK_ROW_LENGTH, stride);
      gl.texImage2D(gl.TEXTURE_2D, 0, inner, columns, rows, 0, format, gl.UNSIGNED_BYTE, bytes);
    };
    upload(0, gl.RED, gl.R8, width, 2 * height, planes.subarray(layout[0].offset), layout[0].stride);
    if (layout.length === 2) {
      upload(1, gl.RG, gl.RG8, width / 2, height, planes.subarray(layout[1].offset), layout[1].stride / 2);
    } else {
      const [u, v] = layout.slice(1), interleaved = new Uint8Array(width * height);
      for (let row = 0; row < height; row++) {
        for (let column = 0; column < width / 2; column++) {
          interleaved[row * width + 2 * column] = planes[u.offset + row * u.stride + column];
          interleaved[row * width + 2 * column + 1] = planes[v.offset + row * v.stride + column];
        }
      }
      upload(1, gl.RG, gl.RG8, width / 2, height, interleaved, width / 2);
    }
    gl.drawArrays(gl.TRIANGLES, 0, 3);
    draw(surface, width, height);
    return performance.now() - started;
  };
})();

// Decodes the stream and draws it. `failed` is called if the decoder gives up, saying whether on HEVC.
function videoPlayer(failed) {
  let frames = 0, decodeTime = 0, codec = AVC, stacked = false;
  const submitted = [];  // when each frame still inside the decoder was handed to it
  const draw = (picture, width, height) => {
    if (canvas.width !== width || canvas.height !== height) {
      if (pointerAt) {
        pointerAt.x *= width / canvas.width;
        pointerAt.y *= height / canvas.height;
      }
      canvas.width = width;
      canvas.height = height;
      place();  // where it is shown and its pointer's size follow the picture's
    }
    context.drawImage(picture, 0, 0);
  };
  // A stacked picture is put together while the next is decoded: one is waiting at most, the newest.
  let unpacking = null, waiting = null;
  const unpack = frame => {
    waiting?.close();
    waiting = frame;
    if (unpacking) return;
    unpacking = (async () => {
      try {
        while (waiting) {
          const next = waiting;
          waiting = null;
          decodeTime += await unpacker(next, draw);
        }
      } finally {
        unpacking = null;  // a picture that could not be unpacked is skipped, not the ones after it
      }
    })();
  };
  const decoder = new VideoDecoder({
    output(frame) {
      decodeTime += performance.now() - submitted.shift();
      frames++;
      if (stacked && unpacker) return unpack(frame);
      draw(frame, frame.displayWidth, frame.displayHeight);
      frame.close();
    },
    error: () => failed(codec === HEVC),
  });
  return {
    // Takes the next piece of the stream, which the host sends whole: the header or tags (see the top of
    // session.js). Video tag data is [frame type | codec, packet type, composition time:3, payload].
    feed(stream) {
      for (let at = stream[0] === FLV_SIGNATURE ? FLV_HEADER : 0; at < stream.length;) {
        const size = stream[at + 1] << 16 | stream[at + 2] << 8 | stream[at + 3];
        const data = stream.subarray(at + TAG_HEAD, at + TAG_HEAD + size);
        if (stream[at] === VIDEO && data[1] === 0) {         // the decoder configuration: avcC or hvcC
          const record = data.slice(5);
          codec = data[0] & 0x0F;
          // Where a frame's tag has its composition offset, a configuration's says whether pictures are stacked.
          stacked = data[2] === 1;
          colourDetail = stacked ? 'full' : 'reduced';
          const avc = () => 'avc1.' + [...record.subarray(1, 4)].map(byte => byte.toString(16).padStart(2, '0')).join('');
          decoder.configure({ codec: codec === HEVC ? hevcCodec(record) : avc(), description: record, optimizeForLatency: true });
        } else if (stream[at] === VIDEO) {
          submitted.push(performance.now());
          decoder.decode(new EncodedVideoChunk({
            type: data[0] >> 4 === 1 ? 'key' : 'delta',
            timestamp: (stream[at + 7] * 0x1000000 + (stream[at + 4] << 16 | stream[at + 5] << 8 | stream[at + 6])) * 1000,
            data: data.subarray(5),
          }));
        }
        at += TAG_HEAD + size + TAG_TAIL;
      }
    },
    // How many frames were drawn since the last call, and how long decoding one took on average, in ms.
    measure() {
      const measured = { frames, decode: decodeTime / (frames || 1) };
      frames = decodeTime = 0;
      return measured;
    },
    close() {
      waiting?.close();
      waiting = null;
      if (decoder.state !== 'closed') decoder.close();
    },
  };
}

// ---- Picture and pointer ----

// The remote pointer's shape, which the pointer over the picture takes on where the host tells it: 16-bit width,
// height and place of its tip, then rows of red, green, blue and alpha. It is drawn as large as the picture's
// pixels are shown here. Browsers take no pointer larger than BIGGEST CSS pixels; the arrow stands in then. A
// session keeps its `shape`, and its `sourceSize`: the canvas's until the host tells the screen's size.
const BIGGEST = 128;
const pictureScale = (width, height, source = canvas) => Math.min(width / source.width, height / source.height);
function showPointer() {
  const { shape, sourceSize } = shown, { width, height } = canvas.getBoundingClientRect();
  const scale = pictureScale(width, height, sourceSize), sharpness = devicePixelRatio;
  const fits = shape && (TOUCH || Math.max(shape.width, shape.height) * scale <= BIGGEST);
  if (!fits) return TOUCH ? $('point').removeAttribute('style') : canvas.style.removeProperty('--pointer');
  const drawn = new OffscreenCanvas(shape.width, shape.height), sized = document.createElement('canvas');
  drawn.getContext('2d').putImageData(shape.image, 0, 0);
  sized.width = Math.max(1, Math.round(shape.width * scale * sharpness));
  sized.height = Math.max(1, Math.round(shape.height * scale * sharpness));
  sized.getContext('2d').drawImage(drawn, 0, 0, sized.width, sized.height);
  const tip = [shape.x, shape.y].map(place => Math.round(place * scale));
  // On a phone the pointer is an element of its own in the middle of the picture, with its tip there.
  if (TOUCH) return Object.assign($('point').style, {
    width: `${shape.width * scale}px`, height: `${shape.height * scale}px`,
    backgroundImage: `url(${sized.toDataURL()})`, translate: `${-tip[0]}px ${-tip[1]}px`,
  });
  canvas.style.setProperty('--pointer', `image-set(url(${sized.toDataURL()}) ${sharpness}x) ${tip.join(' ')}, default`);
}

// On a phone the picture is placed so that the remote pointer, `pointerAt` in the picture's pixels, is in the middle
// of what is seen of it: the part of the window that the phone's keyboard, the key bar and the trackpad leave. The
// trackpad is below the picture, or beside it in a window wider than tall: a column of what the picture leaves of
// the width at the window's full height, at least SIDE_LEAST px wide. Where the phone's keyboard leaves less than
// CRAMPED px above the key bar, there is no trackpad. At `zoom` 1 the whole picture fits there, in the middle of
// what it does not fill. Zoomed in, the picture stays where it is near its edges and the pointer leaves the
// middle instead, so that nothing beside it is seen.
const ARROW = 24;  // a desktop pointer's height in its pixels
const SIDE_LEAST = 260, CRAMPED = 120;
let pointerAt = null, zoom = 1;
function place(resizePointer = true) {
  if (TOUCH) {
    const seen = visualViewport, root = document.documentElement.style, keybar = $('keybar').offsetHeight;
    root.setProperty('--below', `${Math.max(innerHeight - seen.height - seen.offsetTop, 0)}px`);
    const cramped = seen.height - keybar < CRAMPED, side = !cramped && innerWidth > innerHeight;
    document.body.classList.toggle('cramped', cramped);
    const column = Math.round(Math.max(innerWidth - (seen.height - keybar) * canvas.width / canvas.height, SIDE_LEAST));
    document.body.classList.toggle('side', side);
    root.setProperty('--side', `${column}px`);
    const width = side ? innerWidth - column : innerWidth;
    const under = side || cramped ? keybar : $('pad').offsetHeight + keybar, height = Math.max(seen.height - under, 1);
    const scale = pictureScale(width, height) * zoom;
    pointerAt ??= { x: canvas.width / 2, y: canvas.height / 2 };  // until it is moved: the middle
    // Where the picture begins along one side of the window, of which `room` is seen from `start` on.
    const begin = (start, room, at, size) =>
      size <= room ? start + (room - size) / 2 : Math.min(start, Math.max(start + room - size, start + room / 2 - at));
    const x = begin(0, width, pointerAt.x * scale, canvas.width * scale);
    const y = begin(seen.offsetTop, height, pointerAt.y * scale, canvas.height * scale);
    canvas.style.transform = `translate(${x}px, ${y}px) scale(${scale})`;
    // What the menu leaves free: below the pill in the trackpad's top row; in the column, the pill's row and the
    // key bar.
    const row = $('keys').offsetHeight + 2 * parseFloat(getComputedStyle($('pad')).paddingTop);
    root.setProperty('--pad', `${side ? keybar + row : under}px`);
    root.setProperty('--point-x', `${x + pointerAt.x * scale}px`);
    root.setProperty('--point-y', `${y + pointerAt.y * scale}px`);
    // The arrow that stands in for a pointer whose shape the host does not tell is part of the picture: as
    // large as a desktop's is in the host's pixels, shown as large as those are here.
    root.setProperty('--point-size', `${ARROW * pictureScale(width, height, shown.sourceSize) * zoom}px`);
    $('fit').hidden = zoom === 1;
  }
  if (resizePointer) showPointer();
}
addEventListener('resize', place);
visualViewport.addEventListener('resize', place);
visualViewport.addEventListener('scroll', place);

// ---- Sound ----

// Sound arrives as 20 ms Opus packets, each in a message of its own. It is scheduled CUSHION seconds ahead to
// ride out uneven arrival; packets that would play more than MAX_AHEAD seconds from now are dropped, so the sound
// cannot fall behind the picture after a stall.
const CUSHION = 0.05, MAX_AHEAD = 0.15, PACKET_MICROS = 20000;
let speaker, playAt = 0;
const wakeSpeaker = () => speaker.resume();

// Decodes and plays sound packets; null when sound is switched off or the browser cannot decode it.
function soundPlayer() {
  if (settings.sound.value !== 'on' || !window.AudioDecoder) return null;
  // Browsers only let a page play sound once the user has acted on it; connecting is such an act, and where the
  // page connected by itself, the first click or key is.
  speaker ??= new AudioContext({ sampleRate: SOUND_RATE, latencyHint: 'interactive' });
  speaker.resume();
  if (speaker.state !== 'running') for (const act of ['pointerdown', 'keydown']) addEventListener(act, wakeSpeaker, { once: true });
  let packets = 0;
  const decoder = new AudioDecoder({
    output(data) {
      const buffer = speaker.createBuffer(data.numberOfChannels, data.numberOfFrames, data.sampleRate);
      for (let channel = 0; channel < data.numberOfChannels; channel++) {
        data.copyTo(buffer.getChannelData(channel), { planeIndex: channel, format: 'f32-planar' });
      }
      data.close();
      if (playAt > speaker.currentTime + MAX_AHEAD) return;
      if (playAt < speaker.currentTime) playAt = speaker.currentTime + CUSHION;  // the first packet, or after a pause
      const source = speaker.createBufferSource();
      source.buffer = buffer;
      source.connect(speaker.destination);
      source.start(playAt);
      playAt += buffer.duration;
    },
    error() {},
  });
  decoder.configure({ codec: 'opus', sampleRate: SOUND_RATE, numberOfChannels: SOUND_CHANNELS });
  return {
    play: packet => decoder.state === 'configured' && decoder.decode(new EncodedAudioChunk({ type: 'key', timestamp: packets++ * PACKET_MICROS, data: packet })),
    close: () => decoder.state !== 'closed' && decoder.close(),
  };
}
