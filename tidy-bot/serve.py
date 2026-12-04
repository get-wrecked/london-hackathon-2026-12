"""Serves the Tidy Bot page on 127.0.0.1 only, and keeps the last state the page
posts to /state, which GET /state returns (for the director)."""
import http.server, json, os, sys, threading

SITE = os.path.join(os.path.dirname(os.path.abspath(__file__)), "site")
state = {"body": b"{}"}
lock = threading.Lock()


class Handler(http.server.SimpleHTTPRequestHandler):
    def __init__(self, *args, **kwargs):
        super().__init__(*args, directory=SITE, **kwargs)

    def do_POST(self):
        if self.path != "/state":
            self.send_error(404)
            return
        body = self.rfile.read(int(self.headers.get("Content-Length", "0") or 0))
        try:
            json.loads(body)
        except ValueError:
            self.send_error(400)
            return
        with lock:
            state["body"] = body
        self.send_response(204)
        self.end_headers()

    def do_GET(self):
        if self.path == "/state":
            with lock:
                body = state["body"]
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
            return
        super().do_GET()

    def log_message(self, *args):
        pass


port = int(sys.argv[1]) if len(sys.argv) > 1 else 5174
http.server.ThreadingHTTPServer(("127.0.0.1", port), Handler).serve_forever()
