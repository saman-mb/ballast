"""Single-user offline MLX pilot for the Ballast context benchmark only."""
import argparse
from http.server import BaseHTTPRequestHandler, HTTPServer
import json
import os
from pathlib import Path
import pilot

MODEL = "ballast-context-pilot"


def checked_prompt(text):
    data = json.loads(text.split("User: ")[-1].split("\n")[0])
    if not isinstance(data, dict) or tuple(data) != pilot.FIELDS:
        raise ValueError
    for name in pilot.FIELDS[:6]:
        value = data[name]
        if name == "fear_greed" and value is None:
            continue
        if type(value) is not int or not 0 <= value <= 100:
            raise ValueError
    canonical = pilot.prompt(json.dumps(data, separators=(",", ":")))
    if canonical != text or type(data["macro_window"]) is not bool:
        raise ValueError
    return canonical


class Handler(BaseHTTPRequestHandler):
    def setup(self):
        self.request.settimeout(5)
        super().setup()

    def log_message(self, *args):
        pass

    def reply(self, result, status=200):
        encoded = json.dumps(result).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(encoded)))
        self.end_headers()
        self.wfile.write(encoded)

    def do_GET(self):
        if self.path != "/v1/models":
            return self.reply({}, 404)
        self.reply({"data": [{"id": MODEL, "loaded": True}]})

    def do_POST(self):
        if self.path != "/v1/chat/completions":
            return self.reply({}, 404)
        try:
            size = int(self.headers["Content-Length"])
            if not 0 < size <= 4096:
                raise ValueError
            body = json.loads(self.rfile.read(size))
            message, = body["messages"]
            if body["model"] != MODEL or message["role"] != "user":
                raise ValueError
            text = checked_prompt(message["content"])
        except (ValueError, KeyError, TypeError, AttributeError):
            return self.reply({}, 400)
        action = self.server.infer(text)
        if action is None:
            return self.reply({}, 422)
        result = {"role": "assistant", "content": json.dumps({"action": action})}
        self.reply({"model": MODEL, "choices": [{"finish_reason": "stop", "message": result}]})


if __name__ == "__main__":
    os.environ["HF_HUB_OFFLINE"] = "1"
    parser = argparse.ArgumentParser()
    parser.add_argument("--adapter", type=Path, required=True)
    parser.add_argument("--port", type=int, default=18751)
    args = parser.parse_args()
    with HTTPServer(("127.0.0.1", args.port), Handler) as server:
        server.infer = pilot.classifier(str(args.adapter.resolve(strict=True)))
        server.serve_forever()
