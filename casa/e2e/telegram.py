"""A pretend Telegram on this computer."""
import json
import threading
import time
from collections import defaultdict, namedtuple
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

Message = namedtuple("Message", "bot chat text markup id")
NOBODY = "1087968824"  # how Telegram shows administrators who don't say who they are: as a bot


class Telegram:
    """Remembers what was sent, and delivers what a person types or taps."""

    def __init__(self):
        self.sent = []
        self.refuses = None  # (code, reason) while it refuses everything
        self.refused = 0
        self.silent = False  # while it takes everything and never says a word
        self.strangers = set()  # the bots nobody has written to yet; those may only write to groups
        self.slow_for = {}  # the seconds that a message to these chats takes
        self._moved = {}  # the groups that have a new number, and which
        self._updates = defaultdict(list)
        self._files = {}
        self._number = 0
        self._lock = threading.Lock()
        telegram = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *_):
                pass

            def do_POST(self):
                if self.path.startswith("/file/"):
                    return self.answer(telegram._files[self.path.rsplit("/", 1)[1]])
                size = int(self.headers.get("content-length") or 0)
                asked = json.loads(self.rfile.read(size) or "{}")
                _, bot, method = self.path.split("/")
                bot = bot[len("bot"):].split(":")[0]
                if telegram.silent:
                    return telegram._says_nothing()
                chat, more = str(asked.get("chat_id", "-")), {}
                time.sleep(telegram.slow_for.get(chat, 0))
                refuses = telegram.refuses
                if bot in telegram.strangers and not chat.startswith("-"):
                    refuses = 403, "Forbidden: bot can't initiate conversation with a user"
                if chat in telegram._moved and method != "getChat":  # it still tells about the old one
                    refuses = 400, "Bad Request: group chat was upgraded to a supergroup chat"
                    more = {"parameters": {"migrate_to_chat_id": int(telegram._moved[chat])}}
                if refuses:
                    telegram.refused += 1
                    code, reason = refuses
                    answer = {"ok": False, "error_code": code, "description": reason, **more}
                else:
                    answer = {"ok": True, "result": telegram._answer(bot, method, asked)}
                self.answer(json.dumps(answer).encode())

            do_GET = do_POST

            def answer(self, answer):
                try:
                    self.send_response(200)
                    self.send_header("content-length", str(len(answer)))
                    self.end_headers()
                    self.wfile.write(answer)
                except BrokenPipeError:
                    pass  # whoever asked has gone

        self._server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.url = f"http://127.0.0.1:{self._server.server_port}"
        threading.Thread(target=self._server.serve_forever, daemon=True).start()

    def close(self):
        self.silent = False
        self._server.shutdown()
        self._server.server_close()

    def to(self, chat):
        """What was sent to this person or group, oldest first."""
        return [m for m in self.sent if m.chat == chat]

    def writes(self, person, bot, text, at_name=None, group=None):
        """Somebody writes to one of the helpers, or to a group in which this one hears them."""
        said = {"message_id": self._next(), "text": text, **self._from(person)}
        said["from"]["username"] = at_name
        if group:
            said["chat"] = {"id": int(group), "type": "group"}
        if text.startswith("/"):
            length = len(text.split()[0])
            said["entities"] = [{"type": "bot_command", "offset": 0, "length": length}]
        self._deliver(bot, message=said)

    def moves(self, group, to, bot=None, whom=None, told_in_the_new=False):
        """Telegram turns this group into a supergroup, which has a number of its own. That is told in
        both of them, but a bot may miss one, and without a bot nobody hears of it. From then on
        nothing arrives at the old number."""
        self._moved[group] = to
        if not bot:
            return
        said = {"message_id": self._next(), **self._from(whom)}
        if told_in_the_new:
            said["chat"] = {"id": int(to), "type": "supergroup"}
            said["migrate_from_chat_id"] = int(group)
        else:
            said["chat"] = {"id": int(group), "type": "group"}
            said["migrate_to_chat_id"] = int(to)
        self._deliver(bot, message=said)

    def sends(self, person, bot, **what):
        """Somebody sends a picture (photo=b"...") or a voice message (voice=b"...")."""
        [(kind, data)] = what.items()
        self._deliver(bot, message=self._file(kind, data, person))

    def sends_album(self, person, bot, *photos, words):
        """Somebody sends several pictures at once; their words come with the last one."""
        together = [self._file("photo", photo, person) for photo in photos]
        together[-1]["caption"] = words
        for photo in together:
            number = str(together[0]["message_id"])
            self._deliver(bot, message={**photo, "date": together[0]["date"], "media_group_id": number})

    def _file(self, kind, data, person):
        number = self._next()
        self._files[str(number)] = data
        file = {"file_id": str(number), "file_unique_id": f"one{number}", "file_size": len(data)}
        file = [{**file, "width": 90, "height": 90}] if kind == "photo" else {**file, "duration": 2}
        return {"message_id": number, kind: file, **self._from(person)}

    def types(self, message, text):
        """The person who got `message` answers it."""
        said = {"message_id": self._next(), "text": text, **self._from(message.chat)}
        said["reply_to_message"] = {"message_id": message.id, "chat": said["chat"]}
        self._deliver(message.bot, message=said)

    def taps(self, message, label, who=None):
        """The person who got `message` taps the button with this label, or in a group this one."""
        buttons = [b for row in message.markup["inline_keyboard"] for b in row]
        [choice] = [b["callback_data"] for b in buttons if b["text"] == label]
        tapped = {"id": str(self._next()), "data": choice, **self._from(who or message.chat)}
        chat = tapped.pop("chat")
        if who:
            chat = {"id": int(message.chat), "type": "group"}
        tapped["message"] = {"message_id": message.id, "date": 0, "chat": chat}
        self._deliver(message.bot, callback_query=tapped)

    @staticmethod
    def _from(person):
        sender = {"id": int(person), "is_bot": person == NOBODY, "first_name": "Somebody"}
        chat = {"id": int(person), "type": "private"}
        return {"date": int(time.time()), "from": sender, "chat": chat}

    def _says_nothing(self):
        while self.silent:
            time.sleep(0.1)

    def _next(self):
        with self._lock:
            self._number += 1
            return self._number

    def _deliver(self, bot, **update):
        self._updates[bot].append({"update_id": self._next(), **update})

    def _answer(self, bot, method, asked):
        if method == "getUpdates":
            for _ in range(20):
                new = [u for u in self._updates[bot] if u["update_id"] >= asked.get("offset", 0)]
                if new:
                    return new
                time.sleep(0.1)
            return []
        if method in ("sendMessage", "editMessageText"):
            number = self._next()
            chat = str(asked["chat_id"])
            self.sent.append(Message(bot, chat, asked["text"], asked.get("reply_markup"), number))
            return {"message_id": number}
        if method == "getFile":
            return {"file_path": asked["file_id"]}
        if method == "getChat":
            return {"id": int(asked["chat_id"]), "type": "group", "title": "Larks and friends"}
        if method == "getMe":
            return {"id": int(bot), "is_bot": True, "username": f"bot{bot}"}
        return True
