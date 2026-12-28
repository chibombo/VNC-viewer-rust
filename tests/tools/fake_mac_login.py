"""Apple's login (security type 30), shared by the stand-in Macs."""
import hashlib, os, struct
from cryptography.hazmat.primitives.ciphers import Cipher, algorithms, modes

# RFC 2409 group 2, a 1024-bit prime.
P = int(
    "FFFFFFFFFFFFFFFFC90FDAA22168C234C4C6628B80DC1CD129024E088A67CC74020BBEA63B139B22514A08798E3404DD"
    "EF9519B3CD3A431B302B0A6DF25F14374FE1356D6D51C245E485B576625E7EC6F44C42E9A637ED6B0BFF5CB6F406B7ED"
    "EE386BFB5A899FA5AE9F24117C4B1FE649286651ECE65381FFFFFFFFFFFFFFFF", 16)
N = 128


def exact(s, n):
    data = b""
    while len(data) < n:
        part = s.recv(n - len(data))
        if not part:
            raise EOFError
        data += part
    return data


def login(c, user, password):
    """Greet a viewer and check its login. Returns the version it answered with, or None."""
    c.sendall(b"RFB 003.889\n")
    version = exact(c, 12)
    assert version in (b"RFB 003.008\n", b"RFB 003.889\n")
    c.sendall(bytes([4, 30, 33, 36, 35]))
    assert exact(c, 1) == b"\x1e"
    secret = int.from_bytes(os.urandom(N), "big")
    c.sendall(struct.pack(">HH", 2, N) + P.to_bytes(N, "big") + pow(2, secret, P).to_bytes(N, "big"))
    box, public = exact(c, 128), int.from_bytes(exact(c, N), "big")
    key = hashlib.md5(pow(public, secret, P).to_bytes(N, "big")).digest()
    d = Cipher(algorithms.AES(key), modes.ECB()).decryptor()
    plain = d.update(box) + d.finalize()
    got = [plain[:64].split(b"\0")[0].decode(), plain[64:].split(b"\0")[0].decode()]
    ok = got == [user, password]
    print("login", got[0], "accepted" if ok else "refused", flush=True)
    if not ok:
        # Only a basic viewer is told why.
        reason = struct.pack(">I", 21) + b"Authentication failed" if version == b"RFB 003.008\n" else b""
        c.sendall(struct.pack(">I", 1) + reason)
        return None
    c.sendall(struct.pack(">I", 0))
    return version
