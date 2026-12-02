"""Test client: log in, optionally send input messages, record the video stream for a few seconds. With IMAGE set
to a PNG file, it copies that image to the host after a second, as the page does; an image the host copies is
saved as /tmp/from-host.png. With UPLOAD set to files (separated by ":"), it uploads them after a second; files
the host offers are downloaded into /tmp/fetched/. With RATE set, it plays a browser's part for the bitrate
controller and prints second by second what the host allowed and what arrived."""
import base64, hashlib, json, os, socket, ssl, struct, sys, time


class WebSocket:
    """The WebSocket wire format: the host sends whole, unmasked messages."""

    def __init__(self, host, port, context, name):
        self.socket = context.wrap_socket(socket.create_connection((host, port)), server_hostname=name)
        key = base64.b64encode(os.urandom(16))
        # ORIGIN, where set, is the page the connection says it comes from, as a browser says it.
        origin = ("Origin: %s\r\n" % os.environ["ORIGIN"]).encode() if os.environ.get("ORIGIN") else b""
        self.socket.sendall(b"GET /ws HTTP/1.1\r\nHost: x\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n" + origin +
                            b"Sec-WebSocket-Key: " + key + b"\r\nSec-WebSocket-Version: 13\r\n\r\n")
        header = bytearray()
        while b"\r\n\r\n" not in header:
            chunk = self.socket.recv(4096)
            if not chunk:
                raise EOFError("connection closed during WebSocket upgrade")
            header.extend(chunk)
        header, _, self.buffer = header.partition(b"\r\n\r\n")
        self.status = header.split(b"\r\n", 1)[0].decode()

    def send(self, message):
        """Sends a str as a text message, bytes as a binary one."""
        binary = isinstance(message, bytes)
        data = message if binary else message.encode()
        n = len(data)
        if n < 126:
            size = bytes([0x80 | n])
        elif n <= 65535:
            size = b"\xfe" + n.to_bytes(2, "big")
        else:
            size = b"\xff" + n.to_bytes(8, "big")
        mask = os.urandom(4)
        self.socket.sendall((b"\x82" if binary else b"\x81") + size + mask + bytes(b ^ mask[i % 4] for i, b in enumerate(data)))

    def _pop(self):
        buf = self.buffer
        if len(buf) < 2:
            return None
        n = buf[1] & 127
        head = 4 if n == 126 else 10 if n == 127 else 2
        if len(buf) < head:
            return None
        if head > 2:
            n = int.from_bytes(buf[2:head], "big")
        if len(buf) < head + n:
            return None
        message = buf[0] & 15, buf[head:head + n]
        del buf[:head + n]
        return message

    def receive(self, timeout):
        """Return (opcode, body). A timeout has no opcode; socket EOF is also a close (8)."""
        deadline = time.monotonic() + timeout
        while True:
            message = self._pop()
            if message is not None:
                return message
            left = deadline - time.monotonic()
            if left <= 0:
                return None, b""
            self.socket.settimeout(left)
            try:
                chunk = self.socket.recv(1 << 20)
            except (socket.timeout, ssl.SSLWantReadError):
                return None, b""
            if not chunk:
                return 8, b""
            self.buffer.extend(chunk)


password, seconds, out = sys.argv[1], float(sys.argv[2]), sys.argv[3]
messages = [json.loads(m) for m in sys.argv[4:]]

# The host's own certificate where it runs in the same container; another's (HOST) is not checked. PORT and
# ORIGIN reach an installed host by hand, e.g. HOST=main.example.ts.net PORT=443 for a session from another
# machine's page.
certificate = os.path.expanduser("~/.config/remote-desktop/certificate.pem")
if os.path.exists(certificate):
    tls = ssl.create_default_context(cafile=certificate)
else:
    tls = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
    tls.check_hostname, tls.verify_mode = False, ssl.CERT_NONE
ws = WebSocket(os.environ.get("HOST", "127.0.0.1"), int(os.environ.get("PORT", "8765")), tls, os.environ.get("HOST", "localhost"))
print(ws.status)
start = time.time()
ws.send(password if password.startswith("{") else json.dumps({"password": password}))
first = None
arrivals = []
flv = open(out, "wb")
sound = open(out + ".opus", "wb")
packets = 0
stats = []
sent = 0
received, rtt, last_ping = 0, 0.0, 0.0
image, image_sent, incoming = os.environ.get("IMAGE"), False, None
uploads, uploaded, fetching = [path for path in os.environ.get("UPLOAD", "").split(":") if path], False, None
digest = lambda data: hashlib.sha256(data).hexdigest()[:12]
rate, second, allowed, held, video, padding, frames, gap, last_frame = os.environ.get("RATE"), 1, 0, False, 0, 0, 0, 0.0, start
if rate:
    print("   s  allowed  video  padding  fps  gap ms  rtt ms  (kbit/s; * = the host says the link holds the rate back)")
while time.time() - start < seconds:
    if rate and time.time() - start >= second:
        print("%4d %8d %6d %8d %4d %7.0f %7.0f %s" % (second, allowed, video * 8 // 1000, padding * 8 // 1000, frames, gap * 1000, rtt * 1000, "*" if held else ""), flush=True)
        video, padding, frames, gap, second = 0, 0, 0, 0.0, second + 1
    if time.time() - last_ping >= 0.1:  # as a browser does: the host sets the bitrate by what these report
        last_ping = time.time()
        ws.send(json.dumps(["ping", last_ping, round(rtt * 1000), received]))
    # send queued input messages spread out after the first second
    if sent < len(messages) and time.time() - start > 1 + sent * 0.05:
        ws.send(json.dumps(messages[sent]))
        sent += 1
    if image and not image_sent and time.time() - start > 1:  # a header, then pieces under the host's 64 kB
        image_sent, png = True, open(image, "rb").read()
        ws.send(json.dumps(["clipboard", {"type": "image/png", "size": len(png)}]))
        for at in range(0, len(png), 60000):
            ws.send(b"\x0a" + png[at:at + 60000])
        print("clipboard image to the host: %d bytes, %s" % (len(png), digest(png)))
    if uploads and not uploaded and time.time() - start > 1:  # each a header, then its pieces
        uploaded = True
        for index, path in enumerate(uploads):
            content = open(path, "rb").read()
            ws.send(json.dumps(["file", {"name": os.path.basename(path), "size": len(content), "index": index, "count": len(uploads)}]))
            for at in range(0, len(content), 60000):
                ws.send(b"\x0b" + content[at:at + 60000])
            print("uploaded %s: %d bytes, %s" % (os.path.basename(path), len(content), digest(content)))
    opcode, data = ws.receive(0.05)
    if opcode == 8:
        print("server closed after %.2fs" % (time.time() - start))
        break
    received += len(data)
    if opcode == 2 and data:
        if data[0] == 0:  # padding used to measure the link
            padding += len(data)
            continue
        if data[0] == 10 and incoming is not None:  # a piece of an image on the host's clipboard
            incoming[1].extend(data[1:])
            if len(incoming[1]) >= incoming[0]:
                open("/tmp/from-host.png", "wb").write(incoming[1])
                print("clipboard image from the host: %d bytes, %s" % (len(incoming[1]), digest(bytes(incoming[1]))))
                incoming = None
            continue
        if data[0] == 11 and fetching:  # a piece of a file being downloaded
            fetching[1].extend(data[1:])
            if len(fetching[1]) >= fetching[0]["size"]:
                os.makedirs("/tmp/fetched", exist_ok=True)
                open("/tmp/fetched/" + fetching[0]["name"], "wb").write(fetching[1])
                print("downloaded %s: %d bytes, %s" % (fetching[0]["name"], len(fetching[1]), digest(bytes(fetching[1]))))
                fetching = None
            continue
        if data[0] == 7:  # the pointer's shape: sizes, tip, then red, green, blue, alpha
            width, height, tip_x, tip_y = struct.unpack_from(">4H", data, 1)
            pixels = data[9:]
            opaque = sum(alpha > 127 for alpha in pixels[3::4])
            print("pointer shape: %dx%d, tip at %d,%d, %d of %d pixels opaque" % (width, height, tip_x, tip_y, opaque, len(pixels) // 4))
            continue
        arrivals.append(time.time())
        if data[0] == 8:  # one Opus packet, saved with a 2-byte length in front
            sound.write(struct.pack(">H", len(data) - 1) + data[1:])
            packets += 1
        else:
            if len(data) >= 13 and data[0] == 9 and data[12] == 1:  # an FLV video tag with a coded frame, not the configuration
                first = first or time.time() - start
                frames, arrived = frames + 1, time.time()
                gap, last_frame = max(gap, arrived - last_frame), arrived
            video += len(data)
            flv.write(data)
    elif opcode == 1:
        kind, *values = json.loads(data)
        if kind == "ping":
            rtt = time.time() - values[0]
        elif kind == "stats":
            stats.append(values[0])
            allowed, held = values[2], values[3]
        elif kind == "screens":
            names, shown = values
            print("screens: %s, showing %s" % (json.dumps(names), shown))
        elif kind == "files" and values[0]:
            print("offered: %s" % ", ".join("%s (%d bytes)" % (file["name"], file["size"]) for file in values[0]))
            ws.send(json.dumps(["fetch"]))
        elif kind == "file" and values[0]:
            fetching = (values[0], bytearray())
            if values[0]["size"] == 0:
                print("downloaded %s: 0 bytes" % values[0]["name"])
                fetching = None
        elif kind in ("saved", "file-failed"):
            print("the host says, %s: %s" % (kind, json.dumps(values[0], ensure_ascii=False)))
        elif kind == "clipboard" and isinstance(values[0], dict):
            incoming = (values[0]["size"], bytearray())
        elif kind == "clipboard":
            print("clipboard text from the host: %r" % values[0][:80])
        elif kind in ("problems", "ended"):
            print("the host says, %s: %s" % (kind, json.dumps(values[0])))
flv.close()
if stats:
    print("host encode ms per frame, sampled each second: " + " ".join("%.1f" % encode for encode in stats))
sound.close()
print("%d sound packets, %d bytes" % (packets, os.path.getsize(out + ".opus")))
gaps = sorted(b - a for a, b in zip(arrivals, arrivals[1:]))
print("first video after %s s, %d ws messages, %d bytes" % (first and round(first, 2), len(arrivals), os.path.getsize(out)))
if gaps:
    print("gap between messages ms: median %.1f p99 %.1f max %.1f" % (gaps[len(gaps) // 2] * 1e3, gaps[int(len(gaps) * .99)] * 1e3, gaps[-1] * 1e3))
