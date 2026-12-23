"""The website of the made-up house, as far as the engine uses it."""
import json
import threading
from http.server import BaseHTTPRequestHandler, HTTPServer


class Website:
    """Keeps the shopping list, and lets nobody in but the house itself."""

    def __init__(self, root):
        self.crossed_off = {"Lemons": False, "Milk": True}  # each thing on the list
        self.hears = ""  # what it makes of a voice message
        self.refuses = False  # whatever one wants of it
        self.notes = []  # what the helpers said in somebody's chat with one of them
        self.invites = {}  # whom it gave a link to join by
        self.came_by_a_link = []  # with which one, and the number Telegram has for them
        self.is_new = False  # nobody lives here yet, so whoever signs in may make it theirs
        self.founded_by = []
        self._changes = 0
        (root / ".casa").mkdir(exist_ok=True)
        (root / ".casa/auth-confirm.secret").write_text("only this house knows")
        website = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *_):
                pass

            def do_POST(self):
                body = self.rfile.read(int(self.headers.get("content-length") or 0))
                code, answer = 401, {"error": "sign in", "reason": "auth"}
                if self.headers.get("x-casa-auth-secret") == "only this house knows":
                    code, answer = website._answer(self.path.split("?")[0], body)
                answer = json.dumps(answer).encode()
                self.send_response(code)
                self.send_header("content-length", str(len(answer)))
                self.end_headers()
                self.wfile.write(answer)

            do_GET = do_POST

        self._server = HTTPServer(("127.0.0.1", 0), Handler)
        self.url = f"http://127.0.0.1:{self._server.server_port}"
        threading.Thread(target=self._server.serve_forever, daemon=True).start()

    def close(self):
        self._server.shutdown()
        self._server.server_close()

    def _answer(self, path, body):
        if path == "/conversation/transcribe":
            return 200, {"ok": True, "text": self.hears}
        if path == "/thread/note":
            if self.refuses:
                return 503, {"ok": False}
            self.notes.append(json.loads(body))
            return 200, {"ok": True}
        if path == "/auth/found":
            self.founded_by.append(json.loads(body))
            return 200, {"ok": True, "name": self.founded_by[-1]["name"]}
        if path in ("/auth/confirm", "/invite/redeem"):
            link = json.loads(body)
            if self.is_new:
                return 200, {"ok": False, "reason": "empty-roster"}
            self.came_by_a_link.append((link["nonce"], link["telegram_id"]))
            name = path == "/invite/redeem" and self.invites.pop(link["nonce"], None)
            return 200, {"ok": bool(name), "name": name or "", "reason": "expired"}
        if path != "/shopping.json":
            change = json.loads(body)
            if self.refuses or change["weekToken"] != self._changes:
                return 400, {"ok": False, "error": "That list changed."}
            self._changes += 1
            if path == "/shopping/add":
                self.crossed_off[change["text"]] = False
            else:
                self.crossed_off[change["key"]] = change["checked"]
        items = [{"key": k, "text": k, "checked": c} for k, c in self.crossed_off.items()]
        list = [{"store": "Greengrocer", "items": items}]
        return 200, {"ok": True, "groups": list, "weekToken": self._changes}
