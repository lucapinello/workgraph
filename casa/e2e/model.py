"""A pretend model on this computer, for the question of who is meant (docs/48)."""
import json
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer


class ChatModel:
    """Speaks the chat-completions protocol, as any provider and any model at home does.

    `ours` says of a message whether the house has something to do about it.
    """

    def __init__(self, ours):
        self.asked = []  # (the address, the model's name, the key, the family's message)
        model = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *_):
                pass

            def do_POST(self):
                size = int(self.headers.get("content-length") or 0)
                asked = json.loads(self.rfile.read(size) or "{}")
                question = asked["messages"][0]["content"]
                message = question.split("<<<\n", 1)[1].split("\n>>>", 1)[0]
                key = self.headers.get("authorization")
                model.asked.append((self.path, asked.get("model"), key, message))
                # Its two choices change places from one question to the next.
                letter = "A" if ("\nA) ASK" in question) == bool(ours(message)) else "B"
                answer = {"choices": [{"message": {"role": "assistant", "content": letter}}]}
                answer = json.dumps(answer).encode()
                self.send_response(200)
                self.send_header("content-type", "application/json")
                self.send_header("content-length", str(len(answer)))
                self.end_headers()
                self.wfile.write(answer)

        self._server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.url = f"http://127.0.0.1:{self._server.server_port}"
        threading.Thread(target=self._server.serve_forever, daemon=True).start()

    def close(self):
        self._server.shutdown()
        self._server.server_close()
