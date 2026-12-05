#!/usr/bin/env python3
"""Run a program in a GI policy session, and steer the session while it runs.

    python3 sdk/session.py run [options] -- <command> [args...]
    python3 sdk/session.py mock [--seconds N] -- <command> [args...]
    python3 sdk/session.py steer "walk to the red ball"
    python3 sdk/session.py steer --clear
    python3 sdk/session.py reset
    python3 sdk/session.py status

`run` creates a session, starts the command with the session's grant in its
environment, and ends the session when the command exits (or after
`--seconds`, or on Ctrl-C). The command connects with the grant; see the
examples. It gets:

    POLICY_ADDR             the policy server's ip:port
    POLICY_TOKEN            a one-time token: it admits one connection
    POLICY_SERVER_TLS_CERT  the path of the server's certificate, to pin
    GI_SESSION_ID           the session, for the HTTP API
    GI_API_BASE             the API's address
    GI_API_KEY              your key, so the program can steer its own session

Options for `run`:

    --model ID          the model; default GI_MODEL_ID, else the newest QUIC model
    --region NAME       ask for a region (europe-west2, us-east1, ...); default
                        GI_REGION, else the API chooses the nearest region with room
    --actions FILE      the action map: a JSON list of {"action": ..., "keys": [...]}
    --instruction TEXT  what the model is told, once the command has connected
    --seconds N         end the session after N seconds

`mock` runs the command against the mock policy server in examples/mock-server
instead (built on first use): no key, no network, no model, a fixed script of
input. The same environment, but no GI_SESSION_ID, so there is nothing to
steer.

The key is GI_API_KEY from the environment, or from a .env file in this
folder or the nearest one above it inside your home folder, as gi-remote reads
it; GI_MODEL_ID and GI_REGION are read the same way. It is sent to the API only. The standard library is all this needs.
"""
import argparse, json, os, pathlib, signal, subprocess, sys, tempfile, threading, time
import urllib.error, urllib.request

API = os.environ.get("GI_API_BASE", "https://api.generalintuition.com").rstrip("/")
STATE = pathlib.Path(tempfile.gettempdir()) / "gi-policy-session.json"


def say(text):
    print(text, file=sys.stderr, flush=True)


def dotenv():
    """The nearest .env file: here, or the first going up inside your home
    folder, as gi-remote finds it. Its path and its settings, or (None, {})."""
    here, home = pathlib.Path.cwd().resolve(), pathlib.Path.home().resolve()
    folders = [here] + [p for p in here.parents if p == home or home in p.parents]
    for folder in folders:
        env = folder / ".env"
        if env.is_file():
            settings = {}
            for line in env.read_text(encoding="utf-8-sig", errors="replace").splitlines():
                line = line.strip()
                if line.startswith("export "):
                    line = line[7:].strip()
                if "=" in line and not line.startswith("#"):
                    name, value = line.split("=", 1)
                    value = value.strip().strip("'\"")
                    if value and not value.startswith("$"):
                        settings[name.strip()] = value
            return env, settings
    return None, {}


def setting(name):
    """A setting from the environment, else from the nearest .env file."""
    return os.environ.get(name, "").strip() or dotenv()[1].get(name)


def find_key():
    """The key, and where it came from."""
    if os.environ.get("GI_API_KEY", "").strip():
        return os.environ["GI_API_KEY"].strip(), "GI_API_KEY in the environment"
    env, settings = dotenv()
    if settings.get("GI_API_KEY"):
        return settings["GI_API_KEY"], f"GI_API_KEY in {env}"
    sys.exit("No GI API key: set GI_API_KEY, or put GI_API_KEY=<key> in a .env file here.")


def call(key, method, path, body=None):
    """One API call: the answer's JSON, or None for an empty answer."""
    data = None if body is None else json.dumps(body).encode()
    request = urllib.request.Request(API + path, data=data, method=method)
    request.add_header("Authorization", f"Bearer {key}")
    # The API's edge refuses the default urllib agent (Cloudflare error 1010).
    request.add_header("User-Agent", "gi-hackathon-session/1.0")
    if data is not None:
        request.add_header("Content-Type", "application/json")
    try:
        with urllib.request.urlopen(request, timeout=30) as response:
            text = response.read().decode() or "null"
            return json.loads(text)
    except urllib.error.HTTPError as error:
        raise ApiError(error.code, error.read().decode(errors="replace")) from None


class ApiError(Exception):
    def __init__(self, status, text):
        super().__init__(f"HTTP {status}: {text.strip()[:500]}")
        self.status = status


def run(args):
    key, source = find_key()
    say(f"GI API key: {source}")
    model = args.model or setting("GI_MODEL_ID")
    if not model:
        try:
            model = call(key, "GET", "/v1/models/latest?transport=quic")["id"]
        except ApiError as error:
            sys.exit(f"Could not ask for the newest model: {error}")
    body = {"model_id": model}
    region = args.region or setting("GI_REGION")
    if region:
        body["region"] = region
    if args.actions:
        actions = json.loads(pathlib.Path(args.actions).read_text(encoding="utf-8-sig"))
        body["params"] = {"game": actions}
    try:
        session = call(key, "POST", "/v1/sessions", body)
    except ApiError as error:
        sys.exit(f"No session created: {error}")
    sid, grant = session["id"], session["policy_connection"]
    say(f"Session {sid}: model {model}, served in {session.get('region') or 'an unnamed region'}")
    STATE.write_text(json.dumps({"id": sid}))

    folder = tempfile.mkdtemp(prefix="gi-session-")
    cert = pathlib.Path(folder) / "server.pem"
    cert.write_text(grant["cert_pem"])
    env = dict(os.environ, POLICY_ADDR=grant["addr"], POLICY_TOKEN=grant["token"],
               POLICY_SERVER_TLS_CERT=str(cert), GI_SESSION_ID=sid, GI_API_BASE=API, GI_API_KEY=key)

    def end():
        try:
            call(key, "DELETE", f"/v1/sessions/{sid}")
            say(f"Session {sid} ended.")
        except ApiError as error:
            # The server closes a session when its connection closes, so it may be over already.
            if error.status == 409 and "INACTIVE" in str(error):
                say(f"Session {sid} ended.")
            else:
                say(f"Could not end session {sid}: {error}")
        except Exception as error:
            say(f"Could not end session {sid}: {error}")
        try:
            if json.loads(STATE.read_text()).get("id") == sid:
                STATE.unlink()
        except Exception:
            pass
        try:
            cert.unlink(); os.rmdir(folder)
        except OSError:
            pass

    try:
        child = subprocess.Popen(args.command, env=env)
    except OSError as error:            # no such command: the session is not wanted
        end()
        sys.exit(f"Could not start {args.command[0]}: {error}")
    if args.instruction:
        threading.Thread(target=instruct_when_connected, args=(key, sid, args.instruction), daemon=True).start()
    try:
        return supervise(child, args.seconds)
    finally:
        end()


def supervise(child, seconds):
    """Wait for the command, stopping it after `seconds` or on Ctrl-C: first as
    Ctrl-C would (so it can close its session and print its end), then harder."""
    def stop():
        if os.name != "nt":
            child.send_signal(signal.SIGINT)
            try:
                return child.wait(timeout=10)
            except subprocess.TimeoutExpired:
                pass
        child.terminate()
        try:
            return child.wait(timeout=10)
        except subprocess.TimeoutExpired:
            child.kill()
            return child.wait()
    try:
        if seconds:
            try:
                return child.wait(timeout=seconds)
            except subprocess.TimeoutExpired:
                say(f"{seconds:g} s are up: stopping the command.")
                return stop()
        return child.wait()
    except KeyboardInterrupt:
        return stop()


def mock(args):
    here = pathlib.Path(__file__).resolve().parent
    say("Building the mock policy server (examples/mock-server)...")
    built = subprocess.run(["cargo", "build", "-q", "--release", "-p", "gi-mock-server"], cwd=here)
    if built.returncode != 0:
        sys.exit("The mock did not build: see cargo's message above.")
    target = pathlib.Path(os.environ.get("CARGO_TARGET_DIR") or here / "target")
    server = target / "release" / ("gi-mock-server.exe" if os.name == "nt" else "gi-mock-server")
    folder = tempfile.mkdtemp(prefix="gi-mock-")
    cert = pathlib.Path(folder) / "server.pem"
    try:
        mocked = subprocess.Popen([str(server), str(cert), str(args.port)])
    except OSError as error:
        sys.exit(f"Could not start the mock ({server}): {error}")
    try:
        # The mock writes its certificate once it listens.
        deadline = time.time() + 15
        while not (cert.is_file() and cert.stat().st_size):
            if mocked.poll() is not None or time.time() > deadline:
                sys.exit(f"The mock did not start (is port {args.port} in use? try --port).")
            time.sleep(0.1)
        env = {k: v for k, v in os.environ.items() if k not in ("GI_SESSION_ID", "GI_API_KEY")}
        env.update(POLICY_ADDR=f"127.0.0.1:{args.port}", POLICY_TOKEN="mock",
                   POLICY_SERVER_TLS_CERT=str(cert))
        try:
            child = subprocess.Popen(args.command, env=env)
        except OSError as error:
            sys.exit(f"Could not start {args.command[0]}: {error}")
        return supervise(child, args.seconds)
    finally:
        mocked.terminate()
        try:
            mocked.wait(timeout=5)
        except subprocess.TimeoutExpired:
            mocked.kill()
        try:
            cert.unlink(); os.rmdir(folder)
        except OSError:
            pass


def instruct_when_connected(key, sid, text):
    """A session takes an instruction once its client has connected: before
    that the API answers 409. Try for 30 s."""
    for _ in range(60):
        try:
            call(key, "PATCH", f"/v1/sessions/{sid}/params", {"instructions": text})
            say(f"Instruction set: {text}")
            return
        except ApiError as error:
            if error.status != 409:
                say(f"Instruction not set: {error}")
                return
        except Exception:
            pass
        time.sleep(0.5)
    say("Instruction not set: the command did not connect in 30 s.")


def current():
    try:
        return json.loads(STATE.read_text())["id"]
    except Exception:
        sys.exit("No running session: start one with `session.py run`.")


def steer(args):
    key, _ = find_key()
    text = None if args.clear else " ".join(args.text).strip()
    if not args.clear and not text:
        sys.exit('Give the instruction, as in: session.py steer "walk to the red ball", or --clear.')
    call(key, "PATCH", f"/v1/sessions/{current()}/params", {"instructions": text})
    say("Instruction cleared." if text is None else f"Instruction set: {text}")


def reset(args):
    key, _ = find_key()
    call(key, "POST", f"/v1/sessions/{current()}/reset")
    say("The model forgets what it has seen and done so far.")


def status(args):
    key, _ = find_key()
    print(json.dumps(call(key, "GET", f"/v1/sessions/{current()}"), indent=2))


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    sub = parser.add_subparsers(dest="what", required=True)
    r = sub.add_parser("run", help="run a command in a new session")
    r.add_argument("--model"); r.add_argument("--region"); r.add_argument("--actions")
    r.add_argument("--instruction"); r.add_argument("--seconds", type=float)
    r.add_argument("command", nargs=argparse.REMAINDER)
    m = sub.add_parser("mock", help="run a command against the mock policy server, offline")
    m.add_argument("--seconds", type=float); m.add_argument("--port", type=int, default=4433)
    m.add_argument("command", nargs=argparse.REMAINDER)
    s = sub.add_parser("steer", help="change the running session's instruction")
    s.add_argument("--clear", action="store_true"); s.add_argument("text", nargs="*")
    sub.add_parser("reset", help="make the model forget what it has seen and done")
    sub.add_parser("status", help="print the running session's state")
    args = parser.parse_args()
    if args.what in ("run", "mock"):
        if args.command and args.command[0] == "--":
            args.command = args.command[1:]
        if not args.command:
            parser.error("give the command to run, after --")
        sys.exit((run if args.what == "run" else mock)(args) or 0)
    {"steer": steer, "reset": reset, "status": status}[args.what](args)


if __name__ == "__main__":
    main()
