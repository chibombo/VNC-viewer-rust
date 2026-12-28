"""Stands in for macOS Screen Sharing in tests: Apple's login (type 30), then a real VNC server.

    python3 fake_mac.py LISTEN_PORT BACKEND_PORT USERNAME PASSWORD

The backend must accept connections without a password (Xvnc -SecurityTypes None).
"""
import socket, sys, threading
from fake_mac_login import exact, login

port, backend, user, password = int(sys.argv[1]), int(sys.argv[2]), sys.argv[3], sys.argv[4]
def relay(a, b):
    try:
        while data := a.recv(65536):
            b.sendall(data)
    except OSError:
        pass
    for s in (a, b):
        try:
            s.shutdown(socket.SHUT_RDWR)
        except OSError:
            pass


def serve(c):
    # Like an older Mac: it drops anyone who then speaks Apple's version.
    if login(c, user, password) != b"RFB 003.008\n":
        return c.close()
    b = socket.create_connection(("127.0.0.1", backend))
    exact(b, 12); b.sendall(b"RFB 003.008\n")
    exact(b, exact(b, 1)[0]); b.sendall(b"\x01"); exact(b, 4)
    threading.Thread(target=relay, args=(b, c), daemon=True).start()
    relay(c, b)


srv = socket.create_server(("127.0.0.1", port))
while True:
    conn, _ = srv.accept()
    threading.Thread(target=serve, args=(conn,), daemon=True).start()
