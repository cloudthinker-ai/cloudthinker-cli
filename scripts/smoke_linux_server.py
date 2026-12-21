import base64
import http.server
import json
import re
import select
import socket
import socketserver
import ssl
import sys
import threading
import uuid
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

RELEASE_DOWNLOADS = "/cloudthinker-ai/cloudthinker-cli/releases/download/"
AGENT_API = "/api/v1/agent-cli"
AGENT_SESSION_ID = "00000000-0000-4000-8000-000000000003"
AGENT_REPLIES: dict[str, object] = {
    f"{AGENT_API}/models": {
        "models": [
            {
                "id": "pro",
                "name": "Pro",
                "reasoning": False,
                "contextWindow": 200000,
                "maxTokens": 8192,
                "input": ["text"],
            }
        ]
    },
    f"{AGENT_API}/connections": {"xml": "<connections/>", "prefixes": []},
    f"{AGENT_API}/sessions": {
        "conversation_id": AGENT_SESSION_ID,
        "workspace_id": "00000000-0000-4000-8000-000000000002",
        "web_url": f"http://127.0.0.1/chat/{AGENT_SESSION_ID}",
        "auto_mode": {"enabled": True, "can_edit": True},
    },
    f"{AGENT_API}/sessions/{AGENT_SESSION_ID}/entries": {"entries": [], "last_seq": 0},
    f"{AGENT_API}/sessions/{AGENT_SESSION_ID}/credits": {
        "credits_used": 0,
        "tokens_consumed": 0,
    },
    f"{AGENT_API}/executions": {
        "status": "completed",
        "return_code": 0,
        "stdout": "",
        "stderr": "",
    },
    "/api/v1/custom-skills/": [],
}


def last_text(body: dict) -> str:
    content = body["messages"][-1]["content"]
    if isinstance(content, str):
        return content
    texts = []
    for block in content:
        inner = block.get("content", block.get("text", ""))
        texts.append(
            inner
            if isinstance(inner, str)
            else " ".join(part.get("text", "") for part in inner)
        )
    return "\n".join(texts)


def agent_turn(body: dict) -> dict:
    """Script one run: a shell command, then a CRLF edit, then the answer."""
    seen = last_text(body)
    tools = {tool["name"] for tool in body.get("tools", [])}
    system = json.dumps(body.get("system", ""))
    local = re.search(r"Local tools \(([a-z]+)", system)
    print(
        f"smoke-llm: shell tools={sorted(tools & {'bash', 'powershell'})} prompt={local.group(1) if local else '-'}",
        file=sys.stderr,
        flush=True,
    )
    shell = "powershell" if "powershell" in tools else "bash"
    if "bg-42" in seen:
        return {"type": "text", "text": "smoke-background-ok"}
    finished = re.search(r"^- (\S+) ", seen, re.MULTILINE)
    if 'ct_background(action="output"' in seen and finished:
        return {
            "type": "tool_use",
            "name": "ct_background",
            "input": {"action": "output", "taskId": finished.group(1)},
        }
    if "Started background command" in seen:
        return {"type": "text", "text": "smoke-background-started"}
    if "smoke-background" in seen:
        command = "'bg-' + (6 * 7)" if shell == "powershell" else "echo bg-$((6 * 7))"
        return {
            "type": "tool_use",
            "name": "ct_background",
            "input": {"action": "start", "command": command},
        }
    if "smoke-find" in seen:
        return {"type": "tool_use", "name": "find", "input": {"pattern": "src/**/*.cs"}}
    if "App.cs" in seen:
        return {"type": "text", "text": "smoke-search-ok"}
    if "Successfully replaced" in seen:
        version = re.search(r"smoke-shell-42 ps(\d+)", json.dumps(body["messages"]))
        suffix = f" ps{version.group(1)}" if version else ""
        return {"type": "text", "text": f"smoke-agent-ok shell={shell}{suffix}"}
    if "smoke-shell-42" in seen:
        return {
            "type": "tool_use",
            "name": "edit",
            "input": {
                "path": "note.txt",
                "edits": [{"oldText": "state=old", "newText": "state=new"}],
            },
        }
    if "smoke-start" in seen:
        command = (
            "'smoke-shell-' + (6 * 7) + ' ps' + $PSVersionTable.PSVersion.Major"
            if shell == "powershell"
            else "echo smoke-shell-$((6 * 7))"
        )
        return {"type": "tool_use", "name": shell, "input": {"command": command}}
    return {"type": "text", "text": f"smoke-unexpected: {seen[-400:]}"}


def agent_events(block: dict) -> list[dict]:
    is_text = block["type"] == "text"
    start = (
        {"type": "text", "text": ""}
        if is_text
        else {
            "type": "tool_use",
            "id": f"toolu_{uuid.uuid4().hex[:20]}",
            "name": block["name"],
            "input": {},
        }
    )
    delta = (
        {"type": "text_delta", "text": block["text"]}
        if is_text
        else {"type": "input_json_delta", "partial_json": json.dumps(block["input"])}
    )
    return [
        {
            "type": "message_start",
            "message": {
                "id": f"msg_{uuid.uuid4().hex}",
                "type": "message",
                "role": "assistant",
                "model": "pro",
                "content": [],
                "stop_reason": None,
                "usage": {"input_tokens": 1, "output_tokens": 0},
            },
        },
        {"type": "content_block_start", "index": 0, "content_block": start},
        {"type": "content_block_delta", "index": 0, "delta": delta},
        {"type": "content_block_stop", "index": 0},
        {
            "type": "message_delta",
            "delta": {
                "stop_reason": "end_turn" if is_text else "tool_use",
                "stop_sequence": None,
            },
            "usage": {"output_tokens": 1},
        },
        {"type": "message_stop"},
    ]


class Handler(http.server.SimpleHTTPRequestHandler):
    def translate_path(self, path: str) -> str:
        if path.startswith(RELEASE_DOWNLOADS):
            path = "/" + path.rsplit("/", 1)[-1]
        return super().translate_path(path)

    def do_GET(self) -> None:
        route = self.path.split("?", 1)[0]
        if route.startswith("/api/v3/"):
            self.send_error(403)
            return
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
        if route.startswith("/api/v1/"):
            self.reply_json(AGENT_REPLIES.get(route, {}))
            return
        super().do_GET()

    def reply_json(self, payload: object) -> None:
        body = json.dumps(payload).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_POST(self) -> None:
        route = self.path.split("?", 1)[0]
        body = json.loads(
            self.rfile.read(int(self.headers.get("Content-Length") or 0)) or b"{}"
        )
        if not route.startswith(f"{AGENT_API}/llm/"):
            self.reply_json(AGENT_REPLIES.get(route, {}))
            return
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        for event in agent_events(agent_turn(body)):
            self.wfile.write(
                f"event: {event['type']}\ndata: {json.dumps(event)}\n\n".encode()
            )
        self.wfile.flush()

    do_PUT = do_POST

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
