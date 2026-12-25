"""A chat page on this computer for the Codex in ../codex/codexbox. Needs only Python 3.8 or later.

    python3 server.py [--box ../codex/codexbox] [--work FOLDER] [--port 8765]

There is no login: it listens on this computer only and must not be made reachable from others.
"""
import argparse, json, os, re, subprocess, threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

HERE = os.path.dirname(os.path.abspath(__file__))
parser = argparse.ArgumentParser()
parser.add_argument("--box", default=os.path.join(HERE, "..", "codex", "codexbox" + (".exe" if os.name == "nt" else "")))
parser.add_argument("--work", default=os.path.join(HERE, "work"), help="the folder the agent sees")
parser.add_argument("--port", type=int, default=8765)
args = parser.parse_args()
BOX, WORK, PORT = os.path.abspath(args.box), os.path.abspath(args.work), args.port
ORIGINS = {f"http://localhost:{PORT}", f"http://127.0.0.1:{PORT}"}
one_at_a_time = threading.Lock()
running = None


# The same executable, so also its login, but without a terminal and with JSON to read.
def command(prompt, session, read_only):
    cmd = [BOX, "--pocketbox", "exec", "--mem", "2048", "--timeout-ms", "600000",
           "--allow-host", "openai.com", "--allow-host", "chatgpt.com",
           "--private", "/home/user/.codex",
           "-m", f"{WORK}:/work" + (":ro" if read_only else ""), "-w", "/work",
           "--", "codex", "--no-daemon", "exec", "--json", "--skip-git-repo-check"]
    return cmd + (["resume", "--", session, prompt] if session else ["--", prompt])


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def answer(self, code, body=b"", kind="application/json"):
        self.send_response(code)
        self.send_header("Content-Type", kind)
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Cache-Control", "no-store")
        self.end_headers()
        self.wfile.write(body)

    def local(self):
        # Another site open in the same browser must not be able to use the agent.
        return "http://" + self.headers.get("Host", "") in ORIGINS

    def do_GET(self):
        if self.local() and self.path == "/":
            with open(os.path.join(HERE, "index.html"), "rb") as f:
                return self.answer(200, f.read(), "text/html; charset=utf-8")
        self.answer(404)

    def do_POST(self):
        global running
        if not self.local() or self.headers.get("Origin") not in ORIGINS:
            return self.answer(403)
        if self.path == "/stop":
            if running:
                running.terminate()
            return self.answer(200, b"{}")
        if self.path != "/run":
            return self.answer(404)
        try:
            size = int(self.headers.get("Content-Length", 0))
            assert 0 < size < 100_000
            req = json.loads(self.rfile.read(size))
            prompt, session = req["prompt"].strip(), req.get("session") or ""
            assert prompt and "\0" not in prompt and re.fullmatch(r"[0-9a-f-]{0,40}", session)
        except Exception:
            return self.answer(400)
        if not one_at_a_time.acquire(blocking=False):
            return self.answer(409)
        try:
            running = subprocess.Popen(command(prompt, session, bool(req.get("readOnly"))),
                                       stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                                       stderr=subprocess.PIPE)
            errors = []
            reader = threading.Thread(target=lambda: errors.append(running.stderr.read()))
            reader.start()
            self.send_response(200)
            self.send_header("Content-Type", "application/x-ndjson")
            self.end_headers()
            try:
                for line in running.stdout:
                    self.wfile.write(line)
                    self.wfile.flush()
            except OSError:  # the page was closed
                running.terminate()
            code = running.wait()
            reader.join()
            end = {"type": "exit", "code": code,
                   "error": errors[0].decode(errors="replace")[-2000:] if code else ""}
            try:
                self.wfile.write(json.dumps(end).encode() + b"\n")
            except OSError:
                pass
        finally:
            running = None
            one_at_a_time.release()


if __name__ == "__main__":
    if not os.path.isfile(BOX):
        parser.error(f"{BOX} is not there: make it first, see ../README.md")
    os.makedirs(WORK, exist_ok=True)
    print(f"The agent sees {WORK}")
    print(f"http://localhost:{PORT}", flush=True)
    ThreadingHTTPServer(("127.0.0.1", PORT), Handler).serve_forever()
