import base64
import http.server
import json
import select
import socket
import socketserver
import ssl
import sys
import threading
from functools import partial
from pathlib import Path

WHOAMI_PATH = "/api/v1/cli/whoami"
HEALTH_PATH = "/health"
STALE_DATE = "Wed, 21 Oct 2015 07:28:00 GMT"
PROXY_AUTH_EXPECTED = "Basic " + base64.b64encode(b"smoke:pass").decode("ascii")

WHOAMI = json.dumps(
    {
        "user_id": "00000000-0000-4000-8000-000000000001",
        "user_email": "smoke@example.com",
        "workspace_id": "00000000-0000-4000-8000-000000000002",
        "workspace_name": "Smoke",
        "organization_id": None,
    }
).encode()

HEALTH = b'{"status":"ok"}'


class Handler(http.server.SimpleHTTPRequestHandler):
    def do_GET(self) -> None:
        route = self.path.split("?", 1)[0]
        if route == WHOAMI_PATH:
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(WHOAMI)))
            self.end_headers()
            self.wfile.write(WHOAMI)
            return
        if route == HEALTH_PATH:
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(HEALTH)))
            self.end_headers()
            self.wfile.write(HEALTH)
            return
        super().do_GET()

    def log_message(self, format: str, *args: object) -> None:
        return


class SkewHandler(http.server.BaseHTTPRequestHandler):
    def send_response_only(self, code: int, message: str | None = None) -> None:
        super().send_response_only(code, message)

    def send_header(self, keyword: str, value: str) -> None:
        if keyword.lower() == "date":
            value = STALE_DATE
        super().send_header(keyword, value)

    def do_GET(self) -> None:
        route = self.path.split("?", 1)[0]
        if route == WHOAMI_PATH:
            body = b'{"detail":"expired"}'
            self.send_response(401)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
            return
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(HEALTH)))
        self.end_headers()
        self.wfile.write(HEALTH)

    def log_message(self, format: str, *args: object) -> None:
        return


class ConnectProxyHandler(socketserver.StreamRequestHandler):
    def handle(self) -> None:
        raw_head = bytearray()
        while b"\r\n\r\n" not in raw_head and len(raw_head) < 16384:
            chunk = self.connection.recv(4096)
            if not chunk:
                return
            raw_head.extend(chunk)
        head, _, remainder = bytes(raw_head).partition(b"\r\n\r\n")
        lines = head.decode("latin-1", errors="replace").split("\r\n")
        if not lines:
            return
        parts = lines[0].split()
        if len(parts) < 2 or parts[0].upper() != "CONNECT":
            self.connection.sendall(
                b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )
            return
        headers: dict[str, str] = {}
        for line in lines[1:]:
            if ":" in line:
                k, v = line.split(":", 1)
                headers[k.strip().lower()] = v.strip()
        if headers.get("proxy-authorization") != PROXY_AUTH_EXPECTED:
            self.connection.sendall(
                b'HTTP/1.1 407 Proxy Authentication Required\r\n'
                b'Proxy-Authenticate: Basic realm="smoke"\r\n'
                b'Content-Length: 0\r\nConnection: close\r\n\r\n'
            )
            return
        target = parts[1]
        if ":" not in target:
            self.connection.sendall(
                b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )
            return
        host, port_s = target.rsplit(":", 1)
        host = host.strip("[]")
        try:
            port = int(port_s)
            upstream = socket.create_connection((host, port), timeout=10)
        except OSError:
            self.connection.sendall(
                b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )
            return
        try:
            self.connection.sendall(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            if remainder:
                upstream.sendall(remainder)
            sockets = [self.connection, upstream]
            while True:
                readable, _, _ = select.select(sockets, [], [], 30)
                if not readable:
                    break
                for sock in readable:
                    data = sock.recv(16384)
                    if not data:
                        return
                    peer = upstream if sock is self.connection else self.connection
                    peer.sendall(data)
        except OSError:
            pass
        finally:
            upstream.close()


class LocalHTTPServer(http.server.ThreadingHTTPServer):
    # The stock bind does a reverse DNS lookup of 127.0.0.1, which stalls for seconds on macOS runners.
    def server_bind(self) -> None:
        socketserver.TCPServer.server_bind(self)
        self.server_name = "127.0.0.1"
        self.server_port = self.server_address[1]


class ThreadingTCPServer(socketserver.ThreadingMixIn, socketserver.TCPServer):
    allow_reuse_address = True
    daemon_threads = True


def start_tls(directory: Path, cert: str, key: str) -> int:
    secure = LocalHTTPServer(
        ("127.0.0.1", 0), partial(Handler, directory=str(directory))
    )
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.load_cert_chain(cert, key)
    secure.socket = context.wrap_socket(secure.socket, server_side=True)
    threading.Thread(target=secure.serve_forever, daemon=True).start()
    return secure.server_address[1]


def main() -> None:
    args = sys.argv[1:]
    drills = False
    if "--drills" in args:
        drills = True
        args = [a for a in args if a != "--drills"]

    directory = Path(args[0]).resolve()
    server = LocalHTTPServer(
        ("127.0.0.1", 0), partial(Handler, directory=str(directory))
    )
    print(server.server_address[1], flush=True)
    if len(args) >= 3:
        print(start_tls(directory, args[1], args[2]), flush=True)
    if drills:
        proxy = ThreadingTCPServer(("127.0.0.1", 0), ConnectProxyHandler)
        threading.Thread(target=proxy.serve_forever, daemon=True).start()
        print(proxy.server_address[1], flush=True)

        skew = LocalHTTPServer(("127.0.0.1", 0), SkewHandler)
        threading.Thread(target=skew.serve_forever, daemon=True).start()
        print(skew.server_address[1], flush=True)

        if len(args) >= 5:
            print(start_tls(directory, args[3], args[4]), flush=True)
    server.serve_forever()


if __name__ == "__main__":
    main()
