"""Serves the Tidy Bot page on 127.0.0.1 only, and keeps the newest state the
page posts to /state, which GET /state returns (for the director), with its
`age` in seconds.

Only the page itself can post: a post must be JSON (which another site's page
cannot send without asking first, and this server never answers) and name this
server as its host."""
import http.server, json, os, sys, threading, time

SITE = os.path.join(os.path.dirname(os.path.abspath(__file__)), "site")
port = int(sys.argv[1]) if len(sys.argv) > 1 else 5174
HOSTS = {f"127.0.0.1:{port}", f"localhost:{port}"}
state = {"report": {}, "run": None, "seq": -1, "at": None}
lock = threading.Lock()


class Handler(http.server.SimpleHTTPRequestHandler):
    def __init__(self, *args, **kwargs):
        super().__init__(*args, directory=SITE, **kwargs)

    def do_POST(self):
        if self.path != "/state":
            self.send_error(404)
            return
        if self.headers.get("Host") not in HOSTS or \
                self.headers.get_content_type() != "application/json":
            self.send_error(403)
            return
        body = self.rfile.read(int(self.headers.get("Content-Length", "0") or 0))
        try:
            report = json.loads(body)
            run, seq = report.get("run"), int(report.get("seq", 0))
        except (ValueError, AttributeError, TypeError):
            self.send_error(400)
            return
        with lock:
            # Two reports can be in flight at once: keep the newer. A reloaded
            # page is a new run, and starts again.
            if run != state["run"] or seq > state["seq"]:
                state.update(report=report, run=run, seq=seq, at=time.monotonic())
        self.send_response(204)
        self.end_headers()

    def do_GET(self):
        if self.path == "/state":
            with lock:
                # `age`: seconds since the page last reported, so a reader can
                # tell a game that stopped (tab closed or hidden) from one that runs.
                report = dict(state["report"])
                if state["at"] is not None:
                    report["age"] = round(time.monotonic() - state["at"], 2)
            body = json.dumps(report).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
            return
        super().do_GET()

    def log_message(self, *args):
        pass


http.server.ThreadingHTTPServer(("127.0.0.1", port), Handler).serve_forever()
