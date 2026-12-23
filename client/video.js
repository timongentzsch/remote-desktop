// ---- Video ----

let context = null;  // 2D context fallback or lightweight drawImage shim when WebGL2 direct rendering is active
let directGLActive = null;

// What this browser decodes besides plain H.264, asked of it as the stream's own codec string: HEVC, which the
// host sends where its GPU encodes it. A decoder that fails on it after all rules it out for the connections
// that follow. Full colour detail comes in plain 4:2:0 too, stacked (see `unpacker`); a browser without WebGL 2
// asks for it REDUCED.
const HEVC_PROBE = 'hvc1.1.6.L150.B0';
const HEVC_REXT_PROBE = 'hvc1.4.10.L150.B0';
const HEVC_10BIT_PROBE = 'hvc1.2.4.L150.B0';
const REDUCED = '420';  // the colour detail every decoder takes, as the setting names it
// A browser without WebCodecs throws here, in the promise, and still reaches the login.
let decodesHevc = (async () => (await VideoDecoder.isConfigSupported({ codec: HEVC_PROBE, optimizeForLatency: true })).supported === true)().catch(() => false);
let decodesHevc444 = (async () => (await VideoDecoder.isConfigSupported({ codec: HEVC_REXT_PROBE, optimizeForLatency: true })).supported === true)().catch(() => false);
let decodesHevc10 = (async () => (await VideoDecoder.isConfigSupported({ codec: HEVC_10BIT_PROBE, optimizeForLatency: true })).supported === true)().catch(() => false);
let decodesAv1 = (async () => (await VideoDecoder.isConfigSupported({ codec: AV1_PROBE, optimizeForLatency: true })).supported === true)().catch(() => false);

// Full colour detail comes as a 4:2:0 picture of twice the height (native/src/stream/convert.rs): the top half
// the ordinary picture with the colour of each 2x2 block's top left pixel, the bottom half the colour of the
// other three, its brightness plane in four tiles (U above V; the top right pixels' left, the bottom left
// pixels' right) and its colour planes the bottom right pixels'. A decoder hands over its picture's colour
// blended once it is drawn, so the planes are read as they are and put together again on the GPU, into a
// canvas that the picture is then drawn from. Takes `frame` (closing it) and draws it; says how long that took.
const unpacker = (() => {
  const surface = new OffscreenCanvas(2, 2), gl = surface.getContext('webgl2', { alpha: false, antialias: false, depth: false, stencil: false });
  if (!gl) return null;
  if ('drawingBufferColorSpace' in gl) {
    const p3 = typeof matchMedia === 'function' && matchMedia('(color-gamut: p3)').matches;
    try { gl.drawingBufferColorSpace = p3 ? 'display-p3' : 'srgb'; } catch { gl.drawingBufferColorSpace = 'srgb'; }
  }
  const compiled = (type, text) => {
    const shader = gl.createShader(type);
    gl.shaderSource(shader, text);
    gl.compileShader(shader);
    return shader;
  };
  const vertex = compiled(gl.VERTEX_SHADER, `#version 300 es
    void main() { gl_Position = vec4(vec2(gl_VertexID & 1, gl_VertexID >> 1) * 4.0 - 1.0, 0, 1); }`);
  // BT.709, full range, as the host converts (convert.rs). Rows count from the top, the canvas's from the bottom.
  const fragment = compiled(gl.FRAGMENT_SHADER, `#version 300 es
    precision highp float;
    uniform sampler2D luma, chroma, redChroma;
    uniform bool planar;
    uniform vec2 lumaRange, chromaRange;
    uniform ivec2 size;
    out vec4 colour;
    void main() {
      ivec2 at = ivec2(gl_FragCoord.x, float(size.y) - gl_FragCoord.y), block = at >> 1, half_size = size >> 1;
      float y = texelFetch(luma, at, 0).r * lumaRange.x + lumaRange.y;
      vec2 uv;
      if ((at.x & 1) == (at.y & 1)) {
        ivec2 pos = ivec2(block.x, block.y + (at.x & 1) * half_size.y);
        uv = texelFetch(chroma, pos, 0).rg;
        if (planar) uv.y = texelFetch(redChroma, pos, 0).r;
        uv = uv * chromaRange.x + chromaRange.y;
      } else {
        int column = block.x + (at.y & 1) * half_size.x;
        uv = vec2(texelFetch(luma, ivec2(column, size.y + block.y), 0).r,
                  texelFetch(luma, ivec2(column, size.y + half_size.y + block.y), 0).r);
        uv = uv * lumaRange.x + (lumaRange.y - 128.0 / 255.0);
      }
      colour = vec4(y + 1.5748 * uv.y, y - 0.187324 * uv.x - 0.468124 * uv.y, y + 1.8556 * uv.x, 1.0);
    }`);
  const program = gl.createProgram();
  gl.attachShader(program, vertex);
  gl.attachShader(program, fragment);
  gl.linkProgram(program);
  gl.deleteShader(vertex);
  gl.deleteShader(fragment);
  if (!gl.getProgramParameter(program, gl.LINK_STATUS)) return null;
  gl.useProgram(program);
  const planar = gl.getUniformLocation(program, 'planar');
  const lumaRangeLoc = gl.getUniformLocation(program, 'lumaRange');
  const chromaRangeLoc = gl.getUniformLocation(program, 'chromaRange');
  const sizeLoc = gl.getUniformLocation(program, 'size');
  ['luma', 'chroma', 'redChroma'].forEach((name, unit) => {
    const texture = gl.createTexture();
    gl.activeTexture(gl.TEXTURE0 + unit);
    gl.bindTexture(gl.TEXTURE_2D, texture);
    for (const parameter of [gl.TEXTURE_MIN_FILTER, gl.TEXTURE_MAG_FILTER]) gl.texParameteri(gl.TEXTURE_2D, parameter, gl.NEAREST);
    gl.uniform1i(gl.getUniformLocation(program, name), unit);
    // NV12 leaves the third sampler unused, but WebGL still requires a complete texture.
    gl.texImage2D(gl.TEXTURE_2D, 0, gl.R8, 1, 1, 0, gl.RED, gl.UNSIGNED_BYTE, null);
  });
  gl.pixelStorei(gl.UNPACK_ALIGNMENT, 1);
  let planes = new Uint8Array(0), planeCount = 0, lastRowLength = -1, lastLimited = -1;
  return async (frame, draw) => {
    const started = performance.now(), [width, height] = [frame.displayWidth, frame.displayHeight / 2];
    const limited = frame.colorSpace?.fullRange === false ? 1 : 0;
    // Planes as the decoder holds them: NV12 (UV interleaved) or I420 (U and V separate).
    const size = frame.allocationSize();
    if (planes.length < size) planes = new Uint8Array(size);
    const layout = await frame.copyTo(planes).finally(() => frame.close());
    const resize = surface.width !== width || surface.height !== height || planeCount !== layout.length;
    if (resize) {
      planeCount = layout.length;
      [surface.width, surface.height] = [width, height];
      gl.viewport(0, 0, width, height);
      gl.uniform2i(sizeLoc, width, height);
      gl.uniform1i(planar, planeCount === 3 ? 1 : 0);
    }
    if (limited !== lastLimited) {
      lastLimited = limited;
      gl.uniform2f(lumaRangeLoc, limited ? 255 / 219 : 1, limited ? -16 / 219 : 0);
      gl.uniform2f(chromaRangeLoc, limited ? 255 / 224 : 1, limited ? -128 / 224 : -128 / 255);
    }
    for (let unit = 0; unit < layout.length; unit++) {
      const { offset, stride } = layout[unit], pair = unit === 1 && layout.length === 2;
      const w = unit ? width / 2 : width, h = unit ? height : 2 * height, format = pair ? gl.RG : gl.RED;
      const packed = pair ? w * 2 : w;
      const rowLength = stride === packed ? 0 : (pair ? stride / 2 : stride);
      gl.activeTexture(gl.TEXTURE0 + unit);
      if (rowLength !== lastRowLength) gl.pixelStorei(gl.UNPACK_ROW_LENGTH, lastRowLength = rowLength);
      if (resize) gl.texImage2D(gl.TEXTURE_2D, 0, pair ? gl.RG8 : gl.R8, w, h, 0, format, gl.UNSIGNED_BYTE, planes, offset);
      else gl.texSubImage2D(gl.TEXTURE_2D, 0, 0, 0, w, h, format, gl.UNSIGNED_BYTE, planes, offset);
    }
    gl.drawArrays(gl.TRIANGLES, 0, 3);
    draw(surface, width, height);
    return performance.now() - started;
  };
})();

// Direct WebGL2 renderer on the visible <canvas> with 5-tap AMD FidelityFX CAS sharpening for 4:2:0/upscaled text
// and zero-copy stacked 4:4:4 reconstruction (no intermediate OffscreenCanvas -> 2D drawImage copy).
function createDirectGL(target) {
  if (!target?.getContext) return null;
  const gl = target.getContext('webgl2', {
    alpha: false, antialias: false, depth: false, stencil: false,
    desynchronized: true, preserveDrawingBuffer: false, powerPreference: 'high-performance',
  });
  if (!gl) return null;
  if ('drawingBufferColorSpace' in gl) {
    const p3 = typeof matchMedia === 'function' && matchMedia('(color-gamut: p3)').matches;
    try { gl.drawingBufferColorSpace = p3 ? 'display-p3' : 'srgb'; } catch { gl.drawingBufferColorSpace = 'srgb'; }
  }
  const compile = (type, src) => {
    const s = gl.createShader(type);
    gl.shaderSource(s, src);
    gl.compileShader(s);
    return gl.getShaderParameter(s, gl.COMPILE_STATUS) ? s : (gl.deleteShader(s), null);
  };
  const link = (fsSrc) => {
    const vs = compile(gl.VERTEX_SHADER, `#version 300 es
      out vec2 vUv;
      void main() {
        vec2 p = vec2(gl_VertexID & 1, gl_VertexID >> 1) * 4.0 - 1.0;
        vUv = vec2((p.x + 1.0) * 0.5, 1.0 - (p.y + 1.0) * 0.5);
        gl_Position = vec4(p, 0.0, 1.0);
      }`);
    const fs = compile(gl.FRAGMENT_SHADER, fsSrc);
    if (!vs || !fs) return null;
    const p = gl.createProgram();
    gl.attachShader(p, vs); gl.attachShader(p, fs); gl.linkProgram(p);
    gl.deleteShader(vs); gl.deleteShader(fs);
    return gl.getProgramParameter(p, gl.LINK_STATUS) ? p : (gl.deleteProgram(p), null);
  };
  // Single-pass 4-tap Catmull-Rom bicubic (when upscaling) + 5-tap AMD FidelityFX CAS sharpening on VideoFrame.
  const casProg = link(`#version 300 es
    precision highp float;
    uniform sampler2D tex;
    uniform vec2 texel;
    uniform float sharpness;
    uniform float upscale;
    in vec2 vUv;
    out vec4 colour;
    vec3 sampleBicubic(vec2 uv) {
      vec2 tc = uv / texel - 0.5;
      vec2 f = fract(tc);
      tc -= f;
      vec2 f2 = f * f;
      vec2 f3 = f2 * f;
      vec2 w0 = f2 - 0.5 * (f3 + f);
      vec2 w1 = 1.5 * f3 - 2.5 * f2 + 1.0;
      vec2 w3 = 0.5 * (f3 - f2);
      vec2 w2 = 1.0 - w0 - w1 - w3;
      vec2 s0 = w0 + w1;
      vec2 s1 = w2 + w3;
      vec2 f0 = w1 / max(s0, vec2(1e-5));
      vec2 f1 = w3 / max(s1, vec2(1e-5));
      vec2 t0 = (tc - 0.5 + f0) * texel;
      vec2 t1 = (tc + 1.5 + f1) * texel;
      return (texture(tex, vec2(t0.x, t0.y)).rgb * s0.x + texture(tex, vec2(t1.x, t0.y)).rgb * s1.x) * s0.y
           + (texture(tex, vec2(t0.x, t1.y)).rgb * s0.x + texture(tex, vec2(t1.x, t1.y)).rgb * s1.x) * s1.y;
    }
    void main() {
      vec3 e = upscale > 0.5 ? sampleBicubic(vUv) : texture(tex, vUv).rgb;
      if (sharpness <= 0.001) { colour = vec4(e, 1.0); return; }
      vec3 b = texture(tex, vUv + vec2(0.0, -texel.y)).rgb;
      vec3 d = texture(tex, vUv + vec2(-texel.x, 0.0)).rgb;
      vec3 f = texture(tex, vUv + vec2(texel.x, 0.0)).rgb;
      vec3 h = texture(tex, vUv + vec2(0.0, texel.y)).rgb;
      vec3 mn = min(min(min(b, d), min(f, h)), e);
      vec3 mx = max(max(max(b, d), max(f, h)), e);
      vec3 amp = clamp(min(mn, 1.0 - mx) / max(mx, vec3(1e-4)), 0.0, 1.0);
      amp = sqrt(amp);
      float peak = -1.0 / mix(8.0, 5.0, sharpness);
      vec3 w = amp * peak;
      vec3 res = clamp((b * w + d * w + f * w + h * w + e) / (1.0 + 4.0 * w), 0.0, 1.0);
      colour = vec4(res, 1.0);
    }`);
  const stkProg = link(`#version 300 es
    precision highp float;
    uniform sampler2D luma, chroma, redChroma;
    uniform bool planar;
    uniform vec2 lumaRange, chromaRange;
    uniform ivec2 size;
    out vec4 colour;
    void main() {
      ivec2 at = ivec2(gl_FragCoord.x, float(size.y) - gl_FragCoord.y), block = at >> 1, half_size = size >> 1;
      float y = texelFetch(luma, at, 0).r * lumaRange.x + lumaRange.y;
      vec2 uv;
      if ((at.x & 1) == (at.y & 1)) {
        ivec2 pos = ivec2(block.x, block.y + (at.x & 1) * half_size.y);
        uv = texelFetch(chroma, pos, 0).rg;
        if (planar) uv.y = texelFetch(redChroma, pos, 0).r;
        uv = uv * chromaRange.x + chromaRange.y;
      } else {
        int column = block.x + (at.y & 1) * half_size.x;
        uv = vec2(texelFetch(luma, ivec2(column, size.y + block.y), 0).r,
                  texelFetch(luma, ivec2(column, size.y + half_size.y + block.y), 0).r);
        uv = uv * lumaRange.x + (lumaRange.y - 128.0 / 255.0);
      }
      colour = vec4(y + 1.5748 * uv.y, y - 0.187324 * uv.x - 0.468124 * uv.y, y + 1.8556 * uv.x, 1.0);
    }`);
  if (!casProg || !stkProg) return null;
  const frameTex = gl.createTexture();
  gl.activeTexture(gl.TEXTURE0);
  gl.bindTexture(gl.TEXTURE_2D, frameTex);
  for (const p of [gl.TEXTURE_MIN_FILTER, gl.TEXTURE_MAG_FILTER]) gl.texParameteri(gl.TEXTURE_2D, p, gl.LINEAR);
  for (const p of [gl.TEXTURE_WRAP_S, gl.TEXTURE_WRAP_T]) gl.texParameteri(gl.TEXTURE_2D, p, gl.CLAMP_TO_EDGE);
  const casTexel = gl.getUniformLocation(casProg, 'texel');
  const casSharp = gl.getUniformLocation(casProg, 'sharpness');
  const casUpscale = gl.getUniformLocation(casProg, 'upscale');
  gl.useProgram(casProg);
  gl.uniform1i(gl.getUniformLocation(casProg, 'tex'), 0);
  gl.useProgram(stkProg);
  const stkPlanar = gl.getUniformLocation(stkProg, 'planar');
  const stkLumaR = gl.getUniformLocation(stkProg, 'lumaRange');
  const stkChromaR = gl.getUniformLocation(stkProg, 'chromaRange');
  const stkSize = gl.getUniformLocation(stkProg, 'size');
  const stkTex = ['luma', 'chroma', 'redChroma'].map((name, unit) => {
    const t = gl.createTexture();
    gl.activeTexture(gl.TEXTURE0 + unit);
    gl.bindTexture(gl.TEXTURE_2D, t);
    for (const p of [gl.TEXTURE_MIN_FILTER, gl.TEXTURE_MAG_FILTER]) gl.texParameteri(gl.TEXTURE_2D, p, gl.NEAREST);
    gl.uniform1i(gl.getUniformLocation(stkProg, name), unit);
    gl.texImage2D(gl.TEXTURE_2D, 0, gl.R8, 1, 1, 0, gl.RED, gl.UNSIGNED_BYTE, null);
    return t;
  });
  gl.pixelStorei(gl.UNPACK_ALIGNMENT, 1);
  let planes = new Uint8Array(0), planeCount = 0, lastRow = -1, lastLim = -1, lastW = 0, lastH = 0;
  let lastSharp = 0, lastUpscale = 0;
  return {
    drawFrame(frame, w, h, sharp, upscale = false) {
      lastSharp = sharp;
      lastUpscale = upscale ? 1 : 0;
      if (target.width !== w || target.height !== h) {
        target.width = w; target.height = h;
        place();
      }
      gl.viewport(0, 0, w, h);
      gl.useProgram(casProg);
      gl.activeTexture(gl.TEXTURE0);
      gl.bindTexture(gl.TEXTURE_2D, frameTex);
      // Always texImage2D (never texSubImage2D) for zero-copy VideoFrame upload.
      gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA, gl.RGBA, gl.UNSIGNED_BYTE, frame);
      gl.uniform2f(casTexel, 1 / w, 1 / h);
      gl.uniform1f(casSharp, sharp);
      gl.uniform1f(casUpscale, lastUpscale);
      gl.drawArrays(gl.TRIANGLES, 0, 3);
    },
    readPixels(x, y, rw, rh) {
      const w = target.width, h = target.height;
      if (!w || !h) return new ImageData(Math.max(1, rw), Math.max(1, rh));
      gl.viewport(0, 0, w, h);
      gl.useProgram(casProg);
      gl.activeTexture(gl.TEXTURE0);
      gl.bindTexture(gl.TEXTURE_2D, frameTex);
      gl.uniform2f(casTexel, 1 / w, 1 / h);
      gl.uniform1f(casSharp, lastSharp);
      gl.uniform1f(casUpscale, lastUpscale);
      gl.drawArrays(gl.TRIANGLES, 0, 3);
      const buf = new Uint8Array(rw * rh * 4);
      gl.readPixels(x, h - y - rh, rw, rh, gl.RGBA, gl.UNSIGNED_BYTE, buf);
      // Flip rows from WebGL bottom-left origin to ImageData top-left origin.
      const rowBytes = rw * 4, out = new Uint8ClampedArray(buf.length);
      for (let r = 0; r < rh; r++) out.set(buf.subarray((rh - 1 - r) * rowBytes, (rh - r) * rowBytes), r * rowBytes);
      return new ImageData(out, rw, rh);
    },
    async stageStacked(frame) {
      const started = performance.now(), [w, h] = [frame.displayWidth, frame.displayHeight / 2];
      const limited = frame.colorSpace?.fullRange === false ? 1 : 0;
      const size = frame.allocationSize();
      if (planes.length < size) planes = new Uint8Array(size);
      const layout = await frame.copyTo(planes).finally(() => frame.close());
      return { w, h, limited, layout, cost: performance.now() - started };
    },
    presentStacked(staged, onSize) {
      const started = performance.now();
      const { w, h, limited, layout } = staged;
      const resize = target.width !== w || target.height !== h || lastW !== w || lastH !== h || planeCount !== layout.length;
      if (resize) {
        planeCount = layout.length; lastW = w; lastH = h;
        onSize(w, h);
        gl.viewport(0, 0, w, h);
        gl.useProgram(stkProg);
        gl.uniform2i(stkSize, w, h);
        gl.uniform1i(stkPlanar, planeCount === 3 ? 1 : 0);
      } else {
        gl.viewport(0, 0, w, h);
        gl.useProgram(stkProg);
      }
      if (limited !== lastLim) {
        lastLim = limited;
        gl.uniform2f(stkLumaR, limited ? 255 / 219 : 1, limited ? -16 / 219 : 0);
        gl.uniform2f(stkChromaR, limited ? 255 / 224 : 1, limited ? -128 / 224 : -128 / 255);
      }
      for (let unit = 0; unit < layout.length; unit++) {
        const { offset, stride } = layout[unit], pair = unit === 1 && layout.length === 2;
        const tw = unit ? w / 2 : w, th = unit ? h : 2 * h, fmt = pair ? gl.RG : gl.RED;
        const packed = pair ? tw * 2 : tw;
        const rowLength = stride === packed ? 0 : (pair ? stride / 2 : stride);
        gl.activeTexture(gl.TEXTURE0 + unit);
        gl.bindTexture(gl.TEXTURE_2D, stkTex[unit]);
        if (rowLength !== lastRow) gl.pixelStorei(gl.UNPACK_ROW_LENGTH, lastRow = rowLength);
        if (resize) gl.texImage2D(gl.TEXTURE_2D, 0, pair ? gl.RG8 : gl.R8, tw, th, 0, fmt, gl.UNSIGNED_BYTE, planes, offset);
        else gl.texSubImage2D(gl.TEXTURE_2D, 0, 0, 0, tw, th, fmt, gl.UNSIGNED_BYTE, planes, offset);
      }
      gl.drawArrays(gl.TRIANGLES, 0, 3);
      return staged.cost + (performance.now() - started);
    },
    async drawStacked(frame, onSize) {
      return this.presentStacked(await this.stageStacked(frame), onSize);
    },
  };
}
function casSharpness(upscaled, fullChroma) {
  const mode = settings.sharpness?.value ?? 'auto';
  if (mode === 'off') return 0;
  if (mode === 'subtle') return 0.35;
  if (mode === 'crisp') return 0.7;
  return upscaled || !fullChroma ? 0.35 : 0;
}

// How long to hold pictures so that a link that keeps stalling shows even motion, such as macOS Wi-Fi, which
// leaves its channel twice a second. No longer than Priority allows, and not while someone waits for what
// their input does.
const RESPONSE_FIRST = 35, SPIKE_MEMORY = 4000;
function spikeCushion(spikes, now, interval, patience, handsOn) {
  while (spikes.length && now - spikes[0].t > SPIKE_MEMORY) spikes.shift();
  if (handsOn || patience <= RESPONSE_FIRST || spikes.length < 2) return 0;
  return Math.min(130, (patience || 100) + 25, Math.max(...spikes.map(spike => spike.d)) + interval * 0.5);
}

// Decodes the stream and draws it. `failed` is called if the decoder gives up, saying whether on HEVC.
function videoPlayer(failed) {
  let frames = 0, decoded = 0, decodeTime = 0, codec = AVC, stacked = false, native444 = false, bit10 = false, decodeErrors = 0;
  const submitted = [];  // when each frame still inside the decoder was handed to it, plus format snapshot
  const directGL = typeof directGLActive !== 'undefined' && directGLActive
    ? directGLActive
    : (typeof context === 'undefined' || !context) ? createDirectGL(canvas) : null;
  if (directGL && (typeof context === 'undefined' || !context)) {
    directGLActive = directGL;
    context = {
      drawImage(frame) {
        if (!frame || frame.timestamp === undefined) return;
        const upscaled = canvas.clientWidth * (typeof devicePixelRatio === 'number' ? devicePixelRatio : 1) > frame.displayWidth * 1.05;
        directGL.drawFrame(frame, frame.displayWidth, frame.displayHeight, casSharpness(upscaled, directGL.fullChroma), upscaled);
      },
      getImageData: (x, y, w, h) => directGL.readPixels(x, y, w, h),
    };
  } else if (!directGL && (typeof context === 'undefined' || !context) && canvas?.getContext) {
    context = canvas.getContext('2d', { alpha: false, desynchronized: true, colorSpace: 'srgb' });
  }
  const resizeCanvas = (width, height) => {
    if (canvas.width !== width || canvas.height !== height) {
      canvas.width = width;
      canvas.height = height;
      place();  // where it is shown and its pointer's size follow the picture's
    }
  };
  const draw = (move, picture, width, height) => {
    resizeCanvas(width, height);
    context.drawImage(picture, 0, 0);
    if (drag.size) followDrag(move);
    frames++;
  };
  // Usually present one frame per refresh during motion. Keep one in reserve for jitter, but never
  // replay a backlog. A first update after idle goes straight to the canvas for click response.
  const pending = [], interval = 1000 / settings.fps.value;
  const jitterFloor = interval / 3;
  let previous, minTransit = undefined, jitter = 0, refresh, drops = 0;
  const spikes = [];  // recent transit delay spikes (e.g. periodic macOS Wi-Fi AWDL off-channel hops)
  const intervals = [];
  let prevDraw = -Infinity, prevRaf = -Infinity, rafStep = interval, nextDue = -Infinity;
  const noteDraw = now => {
    if (prevDraw > -Infinity && now > prevDraw) {
      intervals.push(now - prevDraw);
      if (intervals.length > 120) intervals.shift();
    }
    prevDraw = now;
  };
  const cushionNow = now => spikeCushion(spikes, now, interval, +settings.patience?.value, drag.size > 0 || handsOn());
  const waitRafUntil = async due => {
    while (true) {
      const ts = await new Promise(requestAnimationFrame);
      if (prevRaf > -Infinity && ts > prevRaf && ts - prevRaf < 100) {
        const dt = Math.min(34, Math.max(4, ts - prevRaf));
        rafStep = rafStep * 0.8 + dt * 0.2;
      }
      prevRaf = ts;
      if (!Number.isFinite(due) || ts >= due - rafStep * 0.45) return ts;
    }
  };
  // Count from the refresh a picture was drawn for: from the end of a slow draw, the next refresh would seem
  // too early and show the same picture again.
  const dueAfter = (drawAt, hurry) => (drawAt - prevRaf < rafStep ? prevRaf : drawAt) + (hurry ? interval * 0.85 : interval);
  let presenting = false, generation = 0, lastDraw = -Infinity, lastStamp = -Infinity;
  const touchDrag = () => drag.size > 0;
  const dragging = () => drag.size || buttonHeld();
  const drop = () => { drops++; pending.shift().frame.close(); };
  function discard() {
    clearInterval(refresh);
    generation++;
    while (pending.length) drop();
    submitted.length = 0;
    decoded = decodeTime = drops = 0;
    intervals.length = 0;
    spikes.length = 0;
    previous = undefined;
    minTransit = undefined;
    jitter = 0;
    lastDraw = lastStamp = prevDraw = prevRaf = nextDue = -Infinity;
    rafStep = interval;
  }
  async function enqueue(frame, move, cost, arrived, frameStacked = stacked, frameNative444 = native444, frameGen = generation) {
    if (frameGen !== generation) { frame.close(); return; }
    // Never draw an un-unpacked double-height stacked frame through the non-stacked path.
    if (!frameStacked && typeof sourceSize !== 'undefined' && sourceSize?.height > 0 && frame.displayHeight >= sourceSize.height * 1.9) {
      frameStacked = true;
    }
    decodeErrors = 0;
    decoded++;
    decodeTime += cost;
    // Track both short-term transit jitter EWMA and periodic multi-frame Wi-Fi/AWDL blackout spikes.
    const transit = arrived - frame.timestamp / 1000;
    if (minTransit === undefined || transit < minTransit) minTransit = transit;
    else minTransit += (transit - minTransit) * 0.004;
    const spike = transit - minTransit;
    if (spike > interval * 1.25 && spike <= 150) {
      const last = spikes[spikes.length - 1];
      if (!last || arrived - last.t >= 200) spikes.push({ t: arrived, d: spike });
      else if (spike > last.d) last.d = spike;
    }
    if (previous !== undefined) {
      const delta = Math.min(interval, Math.abs(transit - previous));
      jitter += (delta - jitter) * (delta > jitter ? 0.25 : 0.05);
    }
    previous = transit;
    const lowLatency = +settings.patience?.value <= RESPONSE_FIRST;
    const cushion = cushionNow(arrived);
    const targetDepth = cushion > 0 ? Math.ceil(cushion / interval) : 0;
    const maxPending = cushion > 0 ? Math.min(10, targetDepth + 3) : (frameStacked ? 1 : 2);
    if (pending.length >= maxPending) drop();
    pending.push({ frame, arrived, move, stacked: frameStacked, native444: frameNative444, gen: frameGen });
    if (presenting) return;
    presenting = true;
    try {
      // Keep smooth VSync rAF pacing during desktop window drags and passive motion; only touch drags bypass rAF.
      const budget = interval + Math.max(jitterFloor, jitter);
      const spaced = !cushion && arrived - lastDraw >= interval && (frame.timestamp - lastStamp) / 1000 > budget;
      if (!lowLatency && !touchDrag() && !spaced && arrived - lastDraw < 2 * interval && (!frameStacked || directGL)) {
        await waitRafUntil(nextDue);
      }
      while (pending.length) {
        const active = dragging();
        const curNow = performance.now();
        const curCushion = cushionNow(curNow);
        const curDepth = curCushion > 0 ? Math.ceil(curCushion / interval) : 0;
        lastDraw = curNow;
        if (!curCushion) while (pending.length > 2) drop();  // held for a cushion that is gone
        if (pending.length > 1) {
          const [first, latest] = pending;
          const span = (latest.frame.timestamp - first.frame.timestamp) / 1000;
          const dropBudget = active ? budget : curCushion > 0 ? Math.max(budget, curCushion + interval * 2) : budget + interval * 0.25;
          if (active || Math.max(lastDraw - first.arrived, span) > dropBudget) drop();
        }
        const next = pending.shift(), current = generation;
        if (next.gen !== current) { next.frame.close(); continue; }
        lastStamp = next.frame.timestamp;
        if (next.stacked && directGL) {
          const staged = await directGL.stageStacked(next.frame);
          if (current !== generation) continue;
          if (prevDraw > -Infinity && (curCushion > 0 || performance.now() < nextDue - rafStep * 0.45)) {
            await waitRafUntil(nextDue);
            if (current !== generation) continue;
          }
          const cost = directGL.presentStacked(staged, (w, h) => current === generation && resizeCanvas(w, h));
          if (current === generation && decoded) {
            const drawAt = performance.now();
            decodeTime += cost;
            if (drag.size) followDrag(next.move);
            frames++;
            noteDraw(drawAt);
            nextDue = dueAfter(drawAt, curCushion > 0 && pending.length > curDepth + 2);
          }
        } else if (next.stacked && unpacker) {
          const cost = await unpacker(next.frame, (...args) => {
            if (current === generation) { draw(next.move, ...args); noteDraw(performance.now()); }
          });
          if (current === generation && decoded) decodeTime += cost;
        } else if (directGL) {
          directGL.fullChroma = next.stacked || next.native444;
          context.drawImage(next.frame, 0, 0);
          const drawAt = performance.now();
          if (drag.size) followDrag(next.move);
          frames++;
          noteDraw(drawAt);
          nextDue = dueAfter(drawAt, curCushion > 0 && pending.length > curDepth + 2);
          next.frame.close();
          if (active || pending.length) await waitRafUntil(nextDue);
        } else {
          draw(next.move, next.frame, next.frame.displayWidth, next.frame.displayHeight);
          const drawAt = performance.now();
          noteDraw(drawAt);
          nextDue = dueAfter(drawAt, curCushion > 0 && pending.length > curDepth + 2);
          next.frame.close();
          if (active || pending.length) await waitRafUntil(nextDue);
        }
      }
    } finally {
      presenting = false;
    }
  }
  const decoder = new VideoDecoder({
    output(frame) {
      const arrived = performance.now();
      const entry = submitted.shift();
      if (!entry || entry.gen !== generation) {
        frame.close();
        return;
      }
      return enqueue(frame, entry.move, arrived - entry.time, arrived, entry.stacked, entry.native444, entry.gen);
    },
    error: () => {
      // Transient decode errors should reset and request a keyframe before disabling HEVC/AV1.
      if (++decodeErrors < MAX_DECODE_ERRORS && decoder.state !== 'closed') {
        discard();
        try { decoder.reset(); } catch {}
        send('refresh');
        return;
      }
      failed(codec === HEVC ? 'hevc' : codec === AV1 ? 'av1' : false);
    },
  });
  return {
    // Takes the next piece of the stream, which the host sends whole: the header or tags (see the top of the
    // script). Video tag data is [frame type | codec, packet type, composition time:3, payload].
    feed(stream) {
      for (let at = stream[0] === FLV_SIGNATURE ? FLV_HEADER : 0; at < stream.length;) {
        const end = at + TAG_HEAD + read24(stream, at + 1);
        const data = stream.subarray(at + TAG_HEAD, end);
        if (stream[at] === VIDEO && data[1] === 0) {         // the decoder configuration: avcC, hvcC or av1C
          discard();
          if (decoder.state === 'configured') decoder.reset();
          const record = data.subarray(VIDEO_HEAD);
          codec = data[0] & 0x0F;
          // Configuration byte 2: 0=4:2:0 8-bit, 1=stacked 4:4:4 8-bit, 2=native 4:4:4 8-bit, 3=4:2:0 10-bit, 4=native 4:4:4 10-bit.
          const mode = data[2];
          stacked = mode === 1;
          native444 = mode === 2 || mode === 4;
          bit10 = mode === 3 || mode === 4;
          colourDetail = (native444 ? 'full (native)' : stacked ? 'full' : 'reduced') + (bit10 ? ' 10-bit' : '');
          const avc = () => 'avc1.' + [...record.subarray(1, 4)].map(byte => byte.toString(16).padStart(2, '0')).join('');
          decoder.configure({
            codec: codec === HEVC ? hevcCodec(record) : codec === AV1 ? av1Codec(record) : avc(),
            description: record,
            optimizeForLatency: true,
            colorSpace: { primaries: 'bt709', transfer: 'iec61966-2-1', matrix: 'bt709', fullRange: true },
          });
        } else if (stream[at] === VIDEO) {
          const now = performance.now();
          // Delta frames depend on earlier frames. Restart at a fresh configuration after sustained
          // decoder overload instead of skipping arbitrary reference frames or draining stale work.
          if (decoder.state !== 'configured') return;
          if (submitted.length >= DECODE_BACKLOG && now - submitted[0].time > DECODE_LIMIT) {
            discard();
            decoder.reset();
            send('refresh');
            refresh = setInterval(() => send('refresh'), RECONNECT);
            return;
          }
          // A touch session carries the last injected move in the tag's three stream ID bytes.
          submitted.push({ time: now, move: read24(stream, at + 8), stacked, native444, gen: generation });
          decoder.decode(new EncodedVideoChunk({
            type: data[0] >> 4 === 1 ? 'key' : 'delta',
            timestamp: (stream[at + 7] * (MASK24 + 1) + read24(stream, at + 4)) * 1000,
            data: data.subarray(VIDEO_HEAD),
          }));
        }
        at = end + TAG_TAIL;
      }
    },
    // How many frames were drawn since the last call, decode mean, and pacing p95/p99/1%-low/drops.
    measure() {
      let p95 = 0, p99 = 0, low1 = 0;
      if (intervals.length) {
        const sorted = intervals.slice().sort((a, b) => a - b);
        const at = p => sorted[Math.min(sorted.length - 1, Math.floor(sorted.length * p))];
        p95 = at(0.95);
        p99 = at(0.99);
        low1 = p99 > 0 ? 1000 / p99 : 0;
      }
      const measured = { frames, decode: decodeTime / (decoded || 1), p95, p99, low1, drops };
      frames = decoded = decodeTime = drops = 0;
      return measured;
    },
    close() {
      discard();
      if (decoder.state !== 'closed') decoder.close();
    },
    presentFrame(frame, move, ms, mode) {
      const fStacked = mode === undefined ? false : mode === 1;
      const fNative444 = mode === 2 || mode === 4;
      return enqueue(frame, move, ms, performance.now(), fStacked, fNative444, generation);
    },
    noteConfig(byte) {
      discard();
      stacked = byte === 1;
      native444 = byte === 2 || byte === 4;
      bit10 = byte === 3 || byte === 4;
      colourDetail = (native444 ? 'full (native)' : stacked ? 'full' : 'reduced') + (bit10 ? ' 10-bit' : '');
    },
  };
}

// ---- Video over UDP ----

// Change the kind on each button event so UDP moves cannot overtake a press or release on the WebSocket.
let moveKind = FIRST_MOVE;

// The session to the host's UDP side: a WebTransport session, which the host's certificate is good for by its
// fingerprint alone. Datagrams that arrive go to `take`. Where the browser or the network will not have it,
// nothing arrives and video stays on the WebSocket; AGAIN ms after it failed or ended, `failed` is called, for
// the host to be asked how to reach it now: its certificate is renewed every day.
function datagramPath(port, fingerprint, token, take, failed) {
  if (!window.WebTransport) return null;
  const bytes = hex => Uint8Array.from(hex.match(/../g), pair => parseInt(pair, 16));
  const identity = bytes(token);
  let transport, writer, closed = false, timer = 0;
  (async () => {
    try {
      const url = `https://${location.hostname}:${port}/`;
      const hashes = [{ algorithm: 'sha-256', value: bytes(fingerprint) }];
      try {
        transport = new WebTransport(url, { serverCertificateHashes: hashes, congestionControl: 'low-latency' });
      } catch {
        transport = new WebTransport(url, { serverCertificateHashes: hashes });
      }
      // Some failures settle only closed. Observe both promises from the start.
      const ready = await Promise.race([transport.ready.then(() => true), transport.closed.then(() => false)]);
      if (closed || !ready) throw Error();
      const d = transport.datagrams;
      // Leave room for a whole frame, including on browsers with the older Streams API.
      if ('incomingMaxBufferedDatagrams' in d) d.incomingMaxBufferedDatagrams = DATAGRAM_BACKLOG;
      else d.incomingHighWaterMark = DATAGRAM_BACKLOG;
      writer = (d.createWritable?.() ?? d.writable).getWriter();
      for (const reader = d.readable.getReader(); ;) {
        const { value, done } = await reader.read();
        if (closed || done) break;
        take(value);
      }
    } catch {}
    writer = null;
    if (!closed) {
      try { transport?.close(); } catch {}
      timer = setTimeout(failed, AGAIN);
    }
  })();
  // What goes to the host (quic.rs) begins with the token, which says who this is, and a byte for what follows;
  // `fill` writes the rest.
  // Preallocate reusable buffers for zero-alloc UDP status and pointer moves.
  const moveBuf = new Uint8Array(DATAGRAM_LENGTH), statusBuf = new Uint8Array(DATAGRAM_LENGTH);
  moveBuf.set(identity);
  statusBuf.set(identity);
  const write = (buf, kind, first, second) => {
    if (!writer || closed) return;
    buf[TOKEN_LENGTH] = kind;
    buf[TOKEN_LENGTH + 1] = first >>> 24;
    buf[TOKEN_LENGTH + 2] = first >>> 16;
    buf[TOKEN_LENGTH + 3] = first >>> 8;
    buf[TOKEN_LENGTH + 4] = first;
    buf[TOKEN_LENGTH + 5] = second >>> 24;
    buf[TOKEN_LENGTH + 6] = second >>> 16;
    buf[TOKEN_LENGTH + 7] = second >>> 8;
    buf[TOKEN_LENGTH + 8] = second;
    writer.write(buf).catch(() => {});
  };
  const scrollBuf = new Uint8Array(DATAGRAM_LENGTH), relBuf = new Uint8Array(DATAGRAM_LENGTH), padBuf = new Uint8Array(DATAGRAM_LENGTH);
  scrollBuf.set(identity);
  relBuf.set(identity);
  padBuf.set(identity);
  return {
    // How the video fares: the last piece used and the first missing.
    say: (used, missing) => write(statusBuf, STATUS_KIND, used, missing),
    // Where the pointer goes: the count of this move, then x and y.
    move: (count, x, y) => write(moveBuf, moveKind, count, x << 16 | (y & 0xFFFF)),
    scroll: (h, v) => write(scrollBuf, SCROLL_KIND, h | 0, v | 0),
    rel: (dx, dy) => write(relBuf, REL_KIND, dx | 0, dy | 0),
    gamepad: (buttons, axes, triggers) => {
      if (!writer || closed) return;
      padBuf[TOKEN_LENGTH] = GAMEPAD_KIND;
      padBuf[TOKEN_LENGTH + 1] = (buttons >>> 8) & 0xFF;
      padBuf[TOKEN_LENGTH + 2] = buttons & 0xFF;
      padBuf[TOKEN_LENGTH + 3] = axes[0] & 0xFF;
      padBuf[TOKEN_LENGTH + 4] = axes[1] & 0xFF;
      padBuf[TOKEN_LENGTH + 5] = axes[2] & 0xFF;
      padBuf[TOKEN_LENGTH + 6] = axes[3] & 0xFF;
      padBuf[TOKEN_LENGTH + 7] = triggers[0] & 0xFF;
      padBuf[TOKEN_LENGTH + 8] = triggers[1] & 0xFF;
      writer.write(padBuf).catch(() => {});
    },
    close() {
      closed = true;
      clearTimeout(timer);
      try { transport?.close(); } catch {}
    },
  };
}

// The same in a worker (worker.js), which decodes too. Null where the browser cannot.
function workerDatagramPath(port, fingerprint, token, onPiece, onFrame, onConfig, onAudio, onBytes, onFailed, onDecodeError) {
  if (typeof Worker !== 'function' || !window.WebTransport || typeof Blob !== 'function') return null;
  try {
    const src = [$('shared').textContent, $('worker').textContent];
    const url = URL.createObjectURL(new Blob(src, { type: 'text/javascript' }));
    const worker = new Worker(url);
    URL.revokeObjectURL(url);
    worker.onmessage = ({ data }) => {
      if (data.t === 'v') onPiece(new Uint8Array(data.b));
      else if (data.t === 'vf') onFrame(data.f, data.m, data.d, data.c);
      else if (data.t === 'vc') onConfig(data.c);
      else if (data.t === 'vr') send('refresh');
      else if (data.t === 've') onDecodeError(data.hevc);
      else if (data.t === 'a') onAudio(new Uint8Array(data.b));
      else if (data.t === 'b') onBytes(data.n);
      else if (data.t === 'f') onFailed();
    };
    worker.onerror = () => { worker.terminate(); onFailed(); };
    worker.postMessage({ t: 'open', host: location.hostname, port, fp: fingerprint, token });
    return {
      say: () => worker.postMessage({ t: 's' }),
      move: (count, x, y) => worker.postMessage({ t: 'm', k: moveKind, c: count, p: x << 16 | (y & 0xFFFF) }),
      scroll: (h, v) => worker.postMessage({ t: 'sc', h: h | 0, v: v | 0 }),
      rel: (dx, dy) => worker.postMessage({ t: 'rl', x: dx | 0, y: dy | 0 }),
      gamepad: (buttons, axes, triggers) => worker.postMessage({ t: 'gp', b: buttons, a: axes, tr: triggers }),
      restart: number => worker.postMessage({ t: 'r', n: number }),
      close: () => { worker.postMessage({ t: 'c' }); worker.terminate(); },
    };
  } catch { return null; }
}
