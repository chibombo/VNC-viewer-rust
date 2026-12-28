"""Stands in for a Mac speaking Apple's version of VNC (RFB 003.889), backed by an X display.

    python3 fast_mac.py LISTEN_PORT X_DISPLAY BACKEND_PORT USERNAME PASSWORD [RETINA] [EVENT_LOG]

It behaves as a Mac does in the ways that matter to the app: Apple's login, the extended greeting,
display layouts, server-side scaling, cached pointer shapes, and updates that are pushed only while
armed. Pictures come from X_DISPLAY; input goes to the VNC server on BACKEND_PORT.
"""
import socket, struct, sys, threading, time, zlib
import cv2, numpy as np
from PIL import ImageGrab
import fake_mac_login as login

port, xdisplay, backend, user, password = int(sys.argv[1]), sys.argv[2], int(sys.argv[3]), sys.argv[4], sys.argv[5]
log = open(sys.argv[6], "w", buffering=1) if len(sys.argv) > 6 else sys.stdout
exact = login.exact


def grab():
    return cv2.cvtColor(np.asarray(ImageGrab.grab(xdisplay=xdisplay)), cv2.COLOR_RGB2BGRA)


class Session:
    def __init__(self, c):
        self.c, self.lock = c, threading.Lock()
        self.scale, self.armed, self.full, self.layout_due = 1.0, False, False, False
        self.deflate = zlib.compressobj(1)
        self.last = None

    def input_link(self):
        b = socket.create_connection(("127.0.0.1", backend))
        exact(b, 12); b.sendall(b"RFB 003.008\n")
        exact(b, exact(b, 1)[0]); b.sendall(b"\x01"); exact(b, 4); b.sendall(b"\x01")
        exact(b, 20); exact(b, struct.unpack(">I", exact(b, 4))[0])
        threading.Thread(target=lambda: [None for _ in iter(lambda: b.recv(65536), b"")], daemon=True).start()
        return b

    def rect(self, x, y, w, h, enc, body):
        self.c.sendall(struct.pack(">BBHHHHHi", 0, 0, 1, x, y, w, h, enc) + body)

    def send_layout(self, w, h):
        sw, sh = round(w * self.scale), round(h * self.scale)
        rec = struct.pack(">ddI4H4HI16x", 2.0, self.scale, 1, 0, 0, h // 2, w // 2, 0, 0, sh, sw, 1)
        body = struct.pack(">HHHHHIIH", 5, w // 2, h // 2, sw, sh, 1, 4, 1) + rec
        self.rect(0, 0, 0, 0, 1105, struct.pack(">H", len(body)) + body)

    def send_cursor(self):
        n = 24
        a = np.tri(n, n, 0, np.uint8) * 255
        px = np.zeros((n, n, 4), np.uint8); px[..., 2] = 255
        z = zlib.compress(px.tobytes() + a.tobytes())
        self.rect(0, 0, n, n, 1104, struct.pack(">II", 9, len(z)) + z)

    def pusher(self):
        while True:
            with self.lock:
                due, armed, full, scale = self.layout_due, self.armed, self.full, self.scale
                if due:
                    self.layout_due = self.armed = False
            frame = grab()
            h, w = frame.shape[:2]
            if due:
                self.send_layout(w, h); self.send_cursor()
                self.last = None
                continue
            if not (armed or full):
                time.sleep(0.004); continue
            if scale != 1:
                frame = cv2.resize(frame, (round(w * scale), round(h * scale)), interpolation=cv2.INTER_AREA)
            if full or self.last is None or self.last.shape != frame.shape:
                x0, y0, x1, y1 = 0, 0, frame.shape[1], frame.shape[0]
                with self.lock:
                    self.full = False
            else:
                diff = cv2.absdiff(frame, self.last).max(axis=2)
                if not diff.any():
                    time.sleep(0.002); continue
                ys, xs = np.where(diff.any(axis=1))[0], np.where(diff.any(axis=0))[0]
                x0, x1, y0, y1 = xs[0], xs[-1] + 1, ys[0], ys[-1] + 1
            self.last = frame
            z = self.deflate.compress(frame[y0:y1, x0:x1].tobytes()) + self.deflate.flush(zlib.Z_SYNC_FLUSH)
            self.rect(x0, y0, x1 - x0, y1 - y0, 6, struct.pack(">I", len(z)) + z)

    def run(self):
        c = self.c
        if not login.login(c, user, password):
            return c.close()
        assert exact(c, 1) == b"\x81", "expected Apple's ClientInit"
        h, w = grab().shape[:2]
        name = bytes.fromhex("0000" "00000012" "bff6e72fec") + bytes(11) + "Alex's MacBook".encode()
        c.sendall(struct.pack(">HH", w, h) + bytes([32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0])
                  + struct.pack(">I", len(name)) + name)
        b = self.input_link()
        started = False
        while True:
            kind = exact(c, 1)[0]
            now = time.time()
            if kind == 0x21:
                n = struct.unpack(">xH", exact(c, 3))[0]; exact(c, n); print("introduction", n, file=log)
            elif kind == 0x0A:
                print("mode", exact(c, 3).hex(), file=log)
            elif kind == 0:
                exact(c, 19)
            elif kind == 2:
                n = struct.unpack(">xH", exact(c, 3))[0]
                encs = struct.unpack(f">{n}i", exact(c, 4 * n)); print("encodings", encs, file=log)
                self.layout_due = 1105 in encs and 1101 in encs
                if not started:
                    started = True
                    # A heartbeat and an unsolicited note must both be stepped over.
                    c.sendall(bytes.fromhex("1400000400010004"))
                    self.rect(0, 0, 0, 0, 1109, struct.pack(">H", 5) + b"hello")
                    threading.Thread(target=self.pusher, daemon=True).start()
            elif kind == 3:
                inc = exact(c, 9)[0]
                if not inc:
                    with self.lock: self.full = True
            elif kind == 9:
                exact(c, 15)
                with self.lock: self.armed = True
                print("armed", file=log)
            elif kind == 8:
                _, f = struct.unpack(">Bd", exact(c, 9))
                print("scale", round(f, 4), file=log)
                with self.lock: self.scale, self.layout_due = f, True
            elif kind == 4:
                m = exact(c, 7); print(f"{now:.6f} key {m[3:].hex()} {m[0]}", file=log); b.sendall(b"\x04" + m)
            elif kind == 5:
                mask, x, y = struct.unpack(">BHH", exact(c, 5))
                print(f"{now:.6f} pointer {mask} {x} {y}", file=log)
                mask = mask & 1 | (mask & 2) << 1 | (mask & 4) >> 1
                b.sendall(struct.pack(">BBHH", 5, mask, x, y))
            elif kind == 0x17:
                body = exact(c, 57)
                dx, dy = struct.unpack(">ii", body[25:33]); print(f"{now:.6f} scroll {-dx} {-dy}", file=log)
            elif kind == 0x0D:
                print("display", exact(c, 7).hex(), file=log); self.layout_due = True
            else:
                raise SystemExit(f"unexpected message {kind}")


srv = socket.create_server(("127.0.0.1", port))
while True:
    conn, _ = srv.accept()
    conn.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
    threading.Thread(target=Session(conn).run, daemon=True).start()
