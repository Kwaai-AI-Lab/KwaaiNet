#!/usr/bin/env python3
"""Live test of a release candidate on a three-machine shard (Mac + two GPU nodes).

    live_test.py MACHINE PHASE [--candidate SHA]     MACHINE: mac, metro-linux, metro-win
    live_test.py go                                  let a waiting phase continue

Phases   mac:    build baseline switch compare loss checks restore
         metros: build switch checks installed restore
         metro-linux also: restart stop start, during the mac's loss

This STOPS AND STARTS THE LIVE NODE. It never touches the installed kwaainet
or its config.

Everything is written to live-test-out/ at the top of the repository:
    status.html   progress page, updates itself; open it in a browser
    push/*.json   one file when a phase starts, waits or ends, announced as "PUSH <path>",
                  for a Claude session to copy to a shared page
    *.log         output of each command

Python 3.8+, standard library only.
"""
import argparse, glob, json, os, platform, re, shutil, signal, subprocess, sys, threading, time
from pathlib import Path

WIN, MAC = os.name == "nt", sys.platform == "darwin"
REPO = Path(__file__).resolve().parents[3]
OUT = Path(os.environ.get("LIVE_TEST_OUT", REPO / "live-test-out"))
HOME = Path(os.environ.get("KWAAINET_HOME", Path.home() / ".kwaainet"))
INSTALLED = os.environ.get("LIVE_TEST_INSTALLED") or shutil.which("kwaainet") or "kwaainet"
OLD, NEW = os.environ.get("LIVE_TEST_OLD", "0.7.7"), os.environ.get("LIVE_TEST_NEW", "0.7.8")
BLOCKS = os.environ.get("LIVE_TEST_BLOCKS", "40")
SCALE = float(os.environ.get("LIVE_TEST_SCALE", "1"))   # tests shorten the waits with this
PROMPT = "Explain in three sentences how a bicycle stays upright."
EXE = "kwaainet.exe" if WIN else "kwaainet"
CANDIDATE = os.environ.get("LIVE_TEST_CANDIDATE") or str(REPO / "core" / "target" / "release" / EXE)
UPDATED = os.environ.get("LIVE_TEST_UPDATED") or (
    r"C:\src\kwu\bin\kwaainet.exe" if WIN else str(Path.home() / "kwu/writable/bin/kwaainet"))
KVCHAT = os.environ.get("KVCHAT") or str(
    REPO.parent / "KwaaiNet/tests/kwaai-compute/pr340-kv-reuse/target/release/kvchat")
TURNS = os.environ.get("KVCHAT_TURNS") or str(Path(KVCHAT).parents[2] / "turns.json")


class Stop(Exception):
    """A step failed and the rest of the phase can't go on."""


class Status:
    """The phase's steps, written out on every change."""

    def __init__(self, machine, phase):
        self.lock = threading.RLock()
        self.all = load("status.json", {"machine": machine, "phases": {}})
        self.key = f"{machine}/{phase}"

    def begin(self, steps):
        machine, phase = self.key.split("/")
        past = load("durations.json", {})
        self.names = [s[0] for s in steps]
        self.p = {"machine": machine, "phase": phase, "state": "running", "started": now(), "ended": None,
                  "steps": [{"name": n, "est": past.get(f"{self.key}/{n}", e), "state": "todo",
                             "started": None, "ended": None, "note": ""} for n, e in steps]}
        self.all["phases"][phase] = self.p
        self.save()

    def step(self, name):
        return self.p["steps"][self.names.index(name)]

    def set(self, name, state, note=None, say=True):
        with self.lock:
            s = self.step(name)
            if state in ("running", "waiting") and not s["started"]:
                s["started"] = now()
            if state in ("pass", "fail", "skip"):
                s["ended"] = now()
                if state == "pass" and s["started"]:
                    past = load("durations.json", {})
                    past[f"{self.key}/{name}"] = max(1, round(s["ended"] - s["started"]))
                    write(OUT / "durations.json", json.dumps(past))
            s["state"] = state
            if note is not None:
                s["note"] = clean(str(note))[:300]
            if state != "running" or (say and s["note"]):
                print(f"{time.strftime('%H:%M:%S')}  {state.upper():7} {name}" + (f": {s['note']}" if s["note"] else ""), flush=True)
            self.save(push=state == "waiting")

    def finish(self, state):
        with self.lock:
            for s in self.p["steps"]:
                if s["state"] in ("running", "waiting"):
                    s["state"], s["ended"] = "fail", now()
                elif s["state"] == "todo":
                    s["state"] = "skip"
            if any(s["state"] == "fail" for s in self.p["steps"]):
                state = "fail"
            self.p["state"], self.p["ended"] = state, now()
            self.save()
            return state

    def save(self, push=True):
        with self.lock:
            self.p["at"] = now()
            write(OUT / "status.json", json.dumps(self.all))
            write(OUT / "status.html", PAGE.replace("__DATA__", json.dumps(self.all).replace("<", "\\u003c")))
            if push:
                f = OUT / "push" / f"{self.p['machine']}-{int(time.time() * 1000)}.json"
                write(f, json.dumps(self.p))
                print(f"PUSH {f}", flush=True)


def now():
    return round(time.time(), 1)


def load(name, default):
    try:
        return json.loads((OUT / name).read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return default


def write(path, text):
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_suffix(path.suffix + ".tmp")
    tmp.write_text(text, encoding="utf-8")
    for _ in range(20):                       # Windows refuses while a browser reads the file
        try:
            return os.replace(tmp, path)
        except PermissionError:
            time.sleep(0.1)
    print(f"could not write {path}", flush=True)


def clean(s):
    return re.sub(r"\x1b\[[0-9;]*[A-Za-z]", "", s)


def sh(cmd, log, timeout=600, env=None, cwd=None, tick=None):
    """Run to a log file, never a pipe: a daemon started from here would hold the pipe open (#416)."""
    path = OUT / f"{log}.log"
    path.parent.mkdir(parents=True, exist_ok=True)
    with open(path, "wb") as f:
        p = subprocess.Popen([str(c) for c in cmd], stdout=f, stderr=subprocess.STDOUT, stdin=subprocess.DEVNULL,
                             env={**os.environ, **(env or {})}, cwd=cwd)
        end = time.time() + timeout
        while p.poll() is None:
            if time.time() > end:
                p.kill(); p.wait()
                return 124, read(path) + f"\ntimed out after {timeout} s"
            if tick:
                tick(path)
            time.sleep(0.2)
    return p.returncode, read(path)


def read(path, most=5_000_000):
    """The end of a text file, without colour codes."""
    try:
        with open(path, "rb") as f:
            f.seek(max(0, os.fstat(f.fileno()).st_size - most))
            return clean(f.read().decode("utf-8", "replace").replace("\r\n", "\n"))
    except OSError:
        return ""


def tail(s, n=2):
    return " / ".join([x.strip() for x in s.splitlines() if x.strip()][-n:])


def need(ok, why):
    if not ok:
        raise Stop(why)


def version(binary):
    code, out = sh([binary, "--version"], "version", 30)
    need(code == 0, f"{binary} does not run: {tail(out)}")
    return out.split()[-1].lstrip("v")


def alive(pid):
    if WIN:
        r = subprocess.run(["tasklist", "/FI", f"PID eq {pid}", "/NH"], capture_output=True, text=True, errors="replace")
        return re.search(rf"\b{pid}\b", r.stdout) is not None
    try:
        os.kill(pid, 0)
        return True
    except ProcessLookupError:
        return False
    except PermissionError:
        return True


def strays():
    """Nodes with no PID file. Only Windows loses track of them this way."""
    if not WIN:
        return []
    r = subprocess.run(["tasklist", "/FI", "IMAGENAME eq kwaainet.exe", "/NH", "/FO", "CSV"],
                       capture_output=True, text=True, errors="replace")
    return re.findall(r'"kwaainet\.exe","(\d+)"', r.stdout)


def exe_of(pid):
    if WIN:
        r = subprocess.run(["powershell", "-NoProfile", "-Command", f"(Get-Process -Id {pid}).Path"],
                           capture_output=True, text=True, errors="replace")
        return r.stdout.strip()
    if os.path.exists(f"/proc/{pid}/exe"):
        return os.readlink(f"/proc/{pid}/exe")
    r = subprocess.run(["ps", "-o", "comm=", "-p", str(pid)], capture_output=True, text=True)
    return r.stdout.strip()


def pid_of(name):
    try:
        return int((HOME / "run" / name).read_text().strip())
    except (OSError, ValueError):
        return None


def wait_go(st, name, note):
    """Pause until `live_test.py go`, which the other machine's result calls for."""
    go = OUT / "go"
    if go.exists():
        go.unlink()
    st.set(name, "waiting", note)
    while not go.exists():
        time.sleep(0.5)
    go.unlink()
    st.set(name, "running", "continuing")


# --- node control -----------------------------------------------------------

def no_service():
    for f in (".config/systemd/user/kwaainet.service", "Library/LaunchAgents/ai.kwaai.kwaainet.plist"):
        need(not (Path.home() / f).exists(),
             "this node runs as a service, which would start the installed version again. "
             "Run `kwaainet service uninstall` first, and `service install` after the test")


def since_switch(name):
    """Lines written since `switch` began. Streamed: a live log can be over a gigabyte."""
    sizes = load("log-sizes.json", None)
    need(sizes is not None, "run the switch phase first")
    path = HOME / "logs" / name
    if path.exists():
        with open(path, "rb") as f:
            f.seek(sizes.get(name, 0) if path.stat().st_size >= sizes.get(name, 0) else 0)
            for line in f:
                yield line.decode("utf-8", "replace")


def stop_node(st, step, binary):
    pids = [p for p in (pid_of("kwaainet.pid"), pid_of("shard.pid")) if p and alive(p)]
    if not pids:
        stray = strays()
        need(not stray, f"no PID file, but kwaainet is running: {stray}. End it first")
        return "no node was running"
    code, out = sh([binary, "stop"], "stop", 90)
    end = time.time() + 60 * SCALE
    while any(map(alive, pids)) and time.time() < end:
        time.sleep(0.5)
    left = [p for p in pids if alive(p)]
    if left and WIN:       # started as Administrator: an ordinary stop can't end it (#343)
        # `stop` has already removed the PID files, so a second `stop` would find nothing.
        kill = "taskkill /F /T " + " ".join(f"/PID {p}" for p in left)
        st.set(step, "waiting", f"In an Administrator PowerShell, run: {kill}   This continues by itself afterwards.")
        end = time.time() + 1800
        while any(map(alive, left)) and time.time() < end:
            time.sleep(1)
        left = [p for p in left if alive(p)]
        st.set(step, "running", "stopped from the Administrator window")
    need(not left, f"still running after stop: {left}. {tail(out)}")
    return f"stopped {', '.join(map(str, pids))}"


def start_flags():
    """The flags the live node was started with, as saved by `switch`."""
    flags = []
    for k, v in (load("start-args.json", None) or {}).items():
        if v is True:
            flags.append("--" + k.replace("_", "-"))
        elif v not in (None, False):
            flags += ["--" + k.replace("_", "-"), str(v)]
    return flags if "--shard" in flags else flags + ["--shard"]


def start_node(binary):
    """Start the node and its shard; wait until this start's shard is ready."""
    t0 = time.time()
    code, out = sh([binary, "start", "--daemon"] + start_flags(), "start", 180)
    need(code == 0, f"start failed: {tail(out)}")
    ready, end = HOME / "run" / "shard.ready", time.time() + 900
    while not (ready.exists() and ready.stat().st_mtime >= t0 - 1):
        pid = pid_of("kwaainet.pid")
        need(time.time() < end, f"the shard was not ready after 15 minutes: {tail(read(HOME / 'logs/shard.log'))}")
        need(time.time() - t0 < 30 * SCALE or (pid and alive(pid)), f"the node is not running: {tail(out)}")
        time.sleep(0.5)
    took, note = time.time() - t0, []
    for f in ("kwaainet.pid", "shard.pid"):
        pid = pid_of(f)
        need(pid and alive(pid), f"{f}: no running process")
        need(same(exe_of(pid), binary), f"{f}: PID {pid} runs {exe_of(pid)}, not {binary}")
    lines = [x for x in read(HOME / "logs/shard.log").splitlines() if "Shard ready" in x]
    note.append(lines[-1].split("Shard ready")[-1].strip(" ()") if lines else "ready")
    return f"ready in {took:.0f} s, {note[0]}"


def same(a, b):
    try:
        return os.path.samefile(a, b)
    except OSError:
        return os.path.normcase(str(a)) == os.path.normcase(str(b))


def gpu():
    code, out = sh(["nvidia-smi", "--query-gpu=memory.used,memory.total", "--format=csv,noheader,nounits"], "gpu", 30)
    need(code == 0, f"nvidia-smi failed: {tail(out)}")
    used, total = [int(x) for x in out.strip().splitlines()[0].split(",")]
    need(used > 12000, f"only {used} MB of GPU memory used: the shard is probably on the CPU")
    if not WIN:            # Windows doesn't list compute processes reliably
        _, apps = sh(["nvidia-smi", "--query-compute-apps=pid", "--format=csv,noheader"], "gpu-apps", 30)
        need(str(pid_of("shard.pid")) in apps.split(), "the shard is not one of the GPU's processes")
    return f"{used / 1024:.1f} of {total / 1024:.0f} GB GPU memory used"


def chain(binary):
    code, out = sh([binary, "shard", "chain", "--total-blocks", BLOCKS], "chain", 120)
    hops = re.findall(r"^\s+(\d+)\s+(\d+)\s+(\S+?)…?\s+\S+\s+(\S+)", out, re.M)
    return hops, f"{BLOCKS}/{BLOCKS} blocks covered" in out


def chain_note(binary, wait=420):     # Windows re-announces only every 270–330 s
    end = time.time() + wait * SCALE
    while True:
        hops, full = chain(binary)
        if full:
            return hops, ", ".join(f"{n} {a}–{b}" for a, b, _, n in hops)
        need(time.time() < end, f"blocks are missing: {hops}")
        time.sleep(5 * SCALE)


def links(binary, hops):
    """direct or relay, for each other machine in the chain"""
    _, out = sh([binary, "p2p", "peers", "list"], "peers", 60)
    found = {}
    for kind, peer in re.findall(r"\[\s*(\w+)\]\s+(12D3\w+)", out):
        for _, _, pre, name in hops:
            if peer.startswith(pre):
                found[name.split("/")[0]] = kind
    return found


def ask(binary, route, tokens=48, prompt=PROMPT, log="ask", timeout=240, env=None):
    code, out = sh([binary, "shard", "run", "--route", route, "--max-tokens", tokens, "--temperature", "1.0",
                    "--stats", prompt], log, timeout, env=env)
    m = re.search(r"Assistant:\s*(.*?)\n\s*\S*\s*Generated \d+ tok", out, re.S)
    ms = re.search(r"Decode avg:\s+(\d+)ms/tok", out)
    return {"ok": code == 0 and bool(m), "answer": " ".join(m[1].split()) if m else "",
            "ms": int(ms[1]) if ms else None, "out": out, "code": code}


def must_ask(binary, route="chain", **kw):
    r = ask(binary, route, **kw)
    need(r["ok"], f"the chat failed: {tail(r['out'])}")
    took = re.search(r"Route:\s+(.*)", r["out"])
    need(route != "chain" or not took or "star" not in took[1], f"asked for chain, got: {took[1] if took else ''}")
    return r


def chat(label, gate=None, tick=None):
    """The six-turn conversation through this node; returns its turns."""
    need(os.path.exists(KVCHAT), f"chat client not found at {KVCHAT}; build it, or set KVCHAT")
    out = OUT / f"chat-{label}.jsonl"
    if out.exists():
        out.unlink()
    cmd = [KVCHAT, "--turns", TURNS, "--out", out, "--label", label, "--conv", f"{label}-{int(time.time())}"]
    code, text = sh(cmd + (["--gate-before", gate] if gate else []), f"chat-{label}", 3600, tick=tick)
    turns = [json.loads(x) for x in out.read_text(encoding="utf-8").splitlines()] if out.exists() else []
    need(code == 0 and len(turns) == 6, f"the chat stopped after {len(turns)} turns: {tail(text)}")
    return turns


def hit(turn):
    # The last word counts: after a restart a turn says HIT first, then MISS.
    return bool(turn["cache"]) and "HIT" in turn["cache"][-1]["state"]


def cache_note(turns):
    return "; ".join(f"{t['turn']}: {'HIT' if hit(t) else 'no cache'} {t['first_token_s']:.1f} s" for t in turns)


# --- phases -----------------------------------------------------------------

def phase_build(st, a):
    def checkout():
        need(a.candidate, "give the commit: --candidate <sha>")
        files = ["core/Cargo.toml", "core/Cargo.lock"]      # an earlier test relabelled these
        _, diff = sh(["git", "diff", "--"] + files, "cargo-edits", 30, cwd=REPO)
        if diff.strip():
            write(OUT / "cargo-edits.patch", diff)
            sh(["git", "checkout", "--"] + files, "git", 30, cwd=REPO)
        for cmd in (["git", "fetch", "-q", "origin"], ["git", "checkout", "-q", "--detach", a.candidate]):
            code, out = sh(cmd, "git", 300, cwd=REPO)
            need(code == 0, tail(out))
        _, head = sh(["git", "rev-parse", "HEAD"], "git", 30, cwd=REPO)
        need(head.strip().startswith(a.candidate), f"at {head.strip()}, wanted {a.candidate}")
        return "at " + head.strip()[:12]

    def patches():
        bash = r"C:\Program Files\Git\bin\bash.exe" if WIN else "bash"     # not WSL's
        code, out = sh([bash, "core/patches/fetch-patches.sh"], "patches", 600, cwd=REPO)
        need(code == 0, tail(out))

    def build():
        n = [0]

        def tick(path):
            c = read(path).count("Compiling ")
            if c != n[0]:
                n[0] = c
                if time.time() - tick.last > 2:
                    tick.last = time.time()
                    st.set("Build", "running", f"{c} crates compiled", say=False)
        tick.last = 0
        cargo = ["cargo", "build", "--release", "-p", "kwaainet", "--features"]
        if MAC:
            cmd = cargo + ["storage,mlx"]
        elif WIN:
            # cl.exe is only on PATH in a Visual Studio prompt, so set one up here.
            where = Path(os.environ.get("ProgramFiles(x86)", r"C:\Program Files (x86)")) / \
                "Microsoft Visual Studio/Installer/vswhere.exe"
            vs = subprocess.run([str(where), "-latest", "-products", "*", "-property", "installationPath"],
                                capture_output=True, text=True).stdout.strip()
            bat = Path(vs) / "VC/Auxiliary/Build/vcvars64.bat"
            need(vs and bat.exists(), "Visual Studio C++ build tools not found")
            write(OUT / "build.bat", f'@call "{bat}" >nul\n@{" ".join(cargo)} cuda-windows -j 8\n')
            cmd = ["cmd", "/c", str(OUT / "build.bat")]
        else:
            cmd = cargo + ["cuda", "-j", "8"]       # uncapped has run this machine out of memory
        code, out = sh(cmd, "build", 4 * 3600, env={"CUDA_COMPUTE_CAP": "80"}, cwd=REPO / "core", tick=tick)
        need(code == 0, tail(out, 3))
        if MAC:
            code, out = sh(["codesign", "-s", "-", "--force", CANDIDATE], "codesign", 60)
            need(code == 0, tail(out))
        return f"{n[0]} crates compiled"

    def check():
        v = version(CANDIDATE)
        need(v == NEW, f"it says {v}, not {NEW}")
        return f"kwaainet {v}"
    steps = [("Check out the candidate", 20, checkout), ("Fetch patched libraries", 15, patches),
             ("Build", 540 if MAC else 2400, build), ("Check the version", 5, check)]
    if not MAC:
        steps.append(("Reference answer on " + OLD, 45, lambda: reference(INSTALLED)))
    return steps


def reference(binary):
    r = must_ask(binary)
    write(OUT / "reference.json", json.dumps(r["answer"]))
    return r["answer"][:120]


def against_reference(binary):
    r, want = must_ask(binary), load("reference.json", None)
    need(want is not None, "no reference answer; run the build or baseline phase first")
    need(r["answer"] == want, f"the answer differs: {r['answer'][:110]} | wanted: {want[:110]}")
    return f"same answer, {r['ms']} ms a token"


def measure(st, binary, label):
    data = {"links": {}, "chain": [], "star": [], "answers": []}

    def servers():
        hops, note = chain_note(binary)
        data["links"] = links(binary, hops)
        return note + ". Links: " + (", ".join(f"{k} {v}" for k, v in data["links"].items()) or "not listed")

    def warm():
        must_ask(binary, tokens=8, prompt="Say hello.")

    def speed(route):
        for i in range(3):
            r = must_ask(binary, route, log=f"{label}-{route}-{i + 1}")
            data[route].append(r["ms"]); data["answers"].append(r["answer"])
            st.set(f"Speed, {route}", "running", f"{data[route]} ms a token", say=False)
        write(OUT / f"{label}.json", json.dumps(data))
        if label == "base":
            write(OUT / "reference.json", json.dumps(data["answers"][0]))
        return f"{sum(data[route]) / 3:.0f} ms a token ({', '.join(map(str, data[route]))})"

    def talk():
        turns = chat(label)
        need("TANGERINE-47" in turns[5]["answer"], f"turn 6 forgot the code word: {turns[5]['answer'][:120]}")
        need(not hit(turns[0]) and all(map(hit, turns[1:])), "cache: " + cache_note(turns))
        return cache_note(turns)
    return data, [("Find all three servers", 10, servers), ("Warm up", 30, warm),
                  ("Speed, chain", 75, lambda: speed("chain")), ("Speed, star", 90, lambda: speed("star")),
                  ("Six-turn chat", 150, talk)]


def phase_baseline(st, a):
    def check():
        v = version(INSTALLED)
        need(v == OLD, f"installed is {v}, not {OLD}")
        return f"kwaainet {v}"
    return [("Check the version", 5, check)] + measure(st, INSTALLED, "base")[1]


def phase_compare(st, a):
    data, steps = measure(st, CANDIDATE, "new")

    def verdict():
        base, bad, note = load("base.json", None), [], []
        need(base, "no baseline to compare with")
        for r in ("chain", "star"):
            b, n = sum(base[r]) / 3, sum(data[r]) / 3
            note.append(f"{r} {b:.0f} → {n:.0f} ms ({(n / b - 1) * 100:+.0f}%)")
            if n > b * 1.1 and base["links"] == data["links"]:
                bad.append(f"{r} is more than 10% slower")
        if base["links"] != data["links"]:
            note.append(f"links differ, so speed is not comparable: {base['links']} then {data['links']}")
        if set(base["answers"]) != set(data["answers"]):
            bad.append("answers differ from the baseline")
        need(not bad, "; ".join(bad + note))
        return "; ".join(note) + "; same answers"
    return [("Let the links settle", 120, lambda: time.sleep(120 * SCALE))] + steps + [("Compare with the baseline", 2, verdict)]


def phase_switch(st, a):
    steps = [("Check before stopping", 10, lambda: ready_to_switch()),
             ("Stop the " + OLD + " node", 15, lambda: stop_node(st, "Stop the " + OLD + " node", INSTALLED))]
    if a.machine == "metro-win":
        steps.insert(1, (f"{OLD} chats through the new nodes", 30, lambda: against_reference(INSTALLED)))
    if MAC or os.environ.get("LIVE_TEST_CLEAN"):
        steps.append(("Clean install, then Ctrl-C", 45, clean_install))
    steps.append((f"Start {NEW} with its shard", 90, lambda: start_node(CANDIDATE)))
    if a.machine != "mac":
        steps.append(("Shard is on the GPU", 5, gpu))
    steps += [("All blocks are served", 300 if WIN else 30, lambda: chain_note(CANDIDATE)[1]),
              ("Same answer as before", 40, lambda: against_reference(CANDIDATE))]
    return steps


def ready_to_switch():
    need(version(CANDIDATE) == NEW, "the candidate is not built")
    need(load("reference.json", None), "no reference answer: run `baseline` (mac) or `build` (metros) first")
    no_service()
    logs = HOME / "logs"
    write(OUT / "log-sizes.json", json.dumps({f: (logs / f).stat().st_size for f in ("kwaainet.log", "shard.log") if (logs / f).exists()}))
    try:                                    # `stop` deletes these, and restore needs them
        write(OUT / "start-args.json", (HOME / "run/start-args.json").read_text(encoding="utf-8"))
    except OSError:
        pass
    return f"{NEW} is built; {OLD} stays installed. Node flags: {' '.join(start_flags())}"


def clean_install():
    """A first start from nothing in the foreground, ended as Ctrl-C does: a signal to the group."""
    home = OUT / "clean-home"
    shutil.rmtree(home, ignore_errors=True)
    log = open(OUT / "clean.log", "wb")
    env = {**os.environ, "KWAAINET_HOME": str(home), "KWAAINET_NO_AUTO_UPDATE": "1"}
    p = subprocess.Popen([CANDIDATE, "start", "--no-contribute"], stdout=log, stderr=log, stdin=subprocess.DEVNULL,
                         env=env, start_new_session=True)
    try:
        end = time.time() + 90
        while "node running" not in read(OUT / "clean.log") + "".join(read(f) for f in glob.glob(str(home / "logs/*.log"))):
            need(p.poll() is None, f"it exited: {tail(read(OUT / 'clean.log'))}")
            need(time.time() < end, f"not running after 90 s: {tail(read(OUT / 'clean.log'))}")
            time.sleep(0.5)
        time.sleep(10 * SCALE)
        t0 = time.time()
        os.killpg(p.pid, signal.SIGINT)
        try:
            p.wait(20)
        except subprocess.TimeoutExpired:
            raise Stop("still running 20 s after Ctrl-C")
        took = time.time() - t0
        time.sleep(1)
        try:
            os.killpg(p.pid, 0)
            raise Stop("a child process outlived Ctrl-C")
        except (ProcessLookupError, PermissionError):
            pass
        return f"started from nothing; Ctrl-C took {took:.1f} s"
    finally:
        try:
            os.killpg(p.pid, signal.SIGKILL)
        except (ProcessLookupError, PermissionError):
            pass
        log.close()


def phase_loss(st, a):
    keep, gate = {}, OUT / "gate"

    def turns():
        name, asked = "Chat while metro-linux restarts", [False]
        if gate.exists():
            gate.unlink()
        go = OUT / "go"
        if go.exists():
            go.unlink()

        def tick(path):
            if not asked[0] and "waiting for" in read(path):
                asked[0] = True
                st.set(name, "waiting", "Turns 1–3 done. Waiting for metro-linux to restart its node (its `restart` phase)")
            if asked[0] and go.exists():
                go.unlink()
                gate.touch()
                st.set(name, "running", "continuing with turn 4")
        t = chat("restart", gate=f"4:{gate}", tick=tick)
        keep["t"] = t
        why = str(t[3]["cache"])
        need("EXPIRED" not in why.upper(), "over 10 minutes passed, so the cache expired and the restart wasn't tested. Run `loss` again")
        need(not hit(t[3]), "turn 4 used a cache that metro-linux had lost")
        need(any("PATH_REBUILD" in i for i in t[3]["incidents"]), f"no PATH_REBUILD in turn 4: {t[3]['incidents']}")
        need(hit(t[4]) and hit(t[5]), "cache after the restart: " + cache_note(t))
        return cache_note(t)

    def answers():
        need("t" in keep, "there is no finished chat to compare")
        new = [json.loads(x) for x in (OUT / "chat-new.jsonl").read_text(encoding="utf-8").splitlines()]
        diff = [t["turn"] for t, n in zip(keep["t"], new) if t["answer"] != n["answer"]]
        need(not diff, f"turns {diff} differ from the chat with no restart")
        return "all six match the chat with no restart"

    def gone():
        name = "A machine is missing"
        wait_go(st, name, "Waiting for metro-linux to stop its node")
        t0 = time.time()
        r = ask(CANDIDATE, "chain", 48, "Say hello.", "missing", 240)
        need(not r["ok"], "the chat worked, so metro-linux was not stopped")
        need(r["code"] != 124, "it hung for 4 minutes instead of failing")
        return f"failed after {time.time() - t0:.0f} s: {tail(r['out'])}"

    def back():
        wait_go(st, "And it comes back", "Waiting for metro-linux to start its node again")
        chain_note(CANDIDATE)
        return against_reference(CANDIDATE)
    return [("Chat while metro-linux restarts", 300, turns), ("Same answers", 2, answers),
            ("A machine is missing", 90, gone), ("And it comes back", 120, back)]


def phase_restart(st, a):
    def restart():
        t0, old = time.time(), pid_of("kwaainet.pid")
        ready = HOME / "run" / "shard.ready"
        code, out = sh([CANDIDATE, "restart"], "restart", 180)
        need(code == 0, tail(out))
        end = time.time() + 540          # past 10 minutes the Mac's cache expires anyway
        while not (pid_of("kwaainet.pid") not in (None, old) and ready.exists() and ready.stat().st_mtime >= t0):
            need(time.time() < end, f"the shard was not ready after 9 minutes: {tail(out)}")
            time.sleep(0.5)
        return f"PID {old} → {pid_of('kwaainet.pid')}, shard ready in {time.time() - t0:.0f} s"
    return [("Restart the node", 90, restart), ("All blocks are served", 30, lambda: chain_note(CANDIDATE)[1])]


def phase_stop(st, a):
    return [("Stop the node", 15, lambda: stop_node(st, "Stop the node", CANDIDATE))]


def phase_start(st, a):
    return [("Start it again", 90, lambda: start_node(CANDIDATE)),
            ("All blocks are served", 30, lambda: chain_note(CANDIDATE)[1])]


def phase_checks(st, a):
    def own_shard():
        # In a home of its own: `config set` refuses while a node runs, and the live
        # file is never touched. The chat still goes through the live node's socket.
        home = OUT / "own-shard-home"
        shutil.rmtree(home, ignore_errors=True)
        home.mkdir(parents=True)
        shutil.copy(HOME / "config.yaml", home)
        env = {"KWAAINET_HOME": str(home)}
        code, out = sh([CANDIDATE, "config", "set", "shard.local_route", "never"], "config", 30, env=env)
        need(code == 0, tail(out))
        r = ask(CANDIDATE, "chain", 8, "Say hello.", "never", 180, env=env)
        need(not r["ok"], "the chat used this node's own shard")
        need("local_route" in r["out"], f"the error does not name the setting: {tail(r['out'])}")
        return tail("\n".join(x for x in r["out"].splitlines() if "local_route" in x), 1)

    def signed():
        last = None
        for x in since_switch("kwaainet.log"):
            if "failing signature checks" in x:
                last = clean(x)
        if not last:
            return "nothing reported"
        need(re.search(r"\b0 bad signature", last), last[-200:])
        return last.split("failing")[-1]

    def panics():
        found = [f"{f}: {clean(x).strip()}" for f in ("kwaainet.log", "shard.log") for x in since_switch(f) if "panicked at" in x]
        need(not found, f"{len(found)}: {found[-1][:200] if found else ''}")
        return "none since the switch"
    steps = [("Still announcing all blocks", 10, lambda: chain_note(CANDIDATE, 60)[1]),
             ("Signed records", 2, signed), ("No crashes in the logs", 2, panics)]
    if a.machine == "mac":
        steps.insert(0, ("Own shard switched off", 60, own_shard))
    return steps


def phase_installed(st, a):
    def check():
        need(os.path.exists(UPDATED), f"{UPDATED} is gone: run the updater test again first")
        v = version(UPDATED)
        need(v == OLD, f"it says {v}, not {OLD}")
        return f"{UPDATED}, {v}"
    return [("Check the updated copy", 5, check),
            ("Stop the candidate", 15, lambda: stop_node(st, "Stop the candidate", CANDIDATE)),
            ("Start the updated copy", 90, lambda: start_node(UPDATED)), ("Shard is on the GPU", 5, gpu),
            ("All blocks are served", 300 if WIN else 30, lambda: chain_note(UPDATED)[1]),
            ("Same answer as before", 40, lambda: against_reference(UPDATED))]


def phase_restore(st, a):
    def check():
        v = version(INSTALLED)
        need(v == OLD, f"installed is {v}, not {OLD}")
        return f"{INSTALLED}, {v}"

    def stop():
        pid = pid_of("kwaainet.pid")
        running = exe_of(pid) if pid and alive(pid) else INSTALLED
        return stop_node(st, "Stop the test node", running if os.path.exists(running) else INSTALLED)
    return [("Check the installed version", 5, check), ("Stop the test node", 15, stop),
            (f"Start {OLD} with its shard", 90, lambda: start_node(INSTALLED)),
            ("All blocks are served", 300 if WIN else 30, lambda: chain_note(INSTALLED)[1]),
            ("Chat works", 40, lambda: must_ask(INSTALLED, tokens=8, prompt="Say hello.")["answer"])]


PHASES = {"mac": ["build", "baseline", "switch", "compare", "loss", "checks", "restore"],
          "metro-linux": ["build", "switch", "restart", "stop", "start", "checks", "installed", "restore"],
          "metro-win": ["build", "switch", "checks", "installed", "restore"]}

PAGE = """<!DOCTYPE html><html lang="en"><meta charset="utf-8"><meta name="viewport" content="width=device-width">
<title>Live test</title><meta http-equiv="refresh" content="3"><style>
:root{color-scheme:light dark}body{font:16px/1.5 system-ui,sans-serif;max-width:900px;margin:0 auto;padding:24px 16px}
h1{font-size:30px;margin:0}h2{margin:28px 0 6px;font-size:20px}ol{list-style:none;padding:0;margin:0}
li{display:grid;grid-template-columns:84px minmax(0,1fr) 110px;gap:10px;padding:7px 0;border-top:1px solid #8884}
small{display:block;opacity:.75;overflow-wrap:anywhere}li>:last-child{text-align:right;font-variant-numeric:tabular-nums}
.pass{color:light-dark(#00713f,#4ad295)}.fail{color:light-dark(#c01818,#ff8a80)}.waiting{color:light-dark(#8a5200,#ffc061)}.running{color:light-dark(#0a4fd0,#8ab4ff)}
.todo,.skip{opacity:.6}b{font-weight:600}</style><h1 id="t"></h1><p id="s"></p><main id="m"></main><script>{
const D=__DATA__,W={pass:'Passed',fail:'Failed',waiting:'Waiting',running:'Running',todo:'To do',skip:'Not run'},
E=s=>String(s).replace(/[&<>"]/g,c=>'&#'+c.charCodeAt(0)+';'),T=s=>{s=Math.max(0,Math.round(s));return s<60?s+' s':s<3600?Math.floor(s/60)+' min '+s%60+' s':Math.floor(s/3600)+' h '+Math.floor(s%3600/60)+' min'},
draw=()=>{const n=Date.now()/1000,P=Object.values(D.phases).sort((a,b)=>b.started-a.started);
document.getElementById('t').textContent='Live test: '+D.machine;
const left=p=>p.steps.reduce((a,s)=>a+(s.ended||s.state=='skip'?0:s.started?Math.max(0,s.est-(n-s.started)):s.est),0);
const c=P[0];document.getElementById('s').textContent=c?(c.ended?c.phase+(c.state=='pass'?' passed':' failed')+' in '+T(c.ended-c.started):c.phase+': about '+T(left(c))+' left'+(c.steps.some(s=>s.state=='waiting')?', plus the wait':'')):'';
document.getElementById('m').innerHTML=P.map(p=>'<h2>'+E(p.phase)+'</h2><ol>'+p.steps.map(s=>{const e=s.started?(s.ended||n)-s.started:0;
return '<li><b class="'+s.state+'">'+W[s.state]+'</b><div>'+E(s.name)+'<small>'+E(s.note)+'</small></div><span>'+(s.ended&&s.started?T(e):s.state=='running'?(e>s.est?T(e-s.est)+' over':T(s.est-e)+' left'):s.state=='todo'?'~'+T(s.est):'')+'</span></li>'}).join('')+'</ol>').join('')};
draw();setInterval(draw,1000)}</script></html>"""


def main():
    for s in (sys.stdout, sys.stderr):
        if hasattr(s, "reconfigure"):
            s.reconfigure(encoding="utf-8", errors="replace")
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("machine", choices=list(PHASES) + ["go"])
    ap.add_argument("phase", nargs="?")
    ap.add_argument("--candidate", help="commit to build (build phase)")
    a = ap.parse_args()
    if a.machine == "go":
        OUT.mkdir(parents=True, exist_ok=True)
        (OUT / "go").touch()
        return 0
    if a.phase not in PHASES[a.machine]:
        ap.error(f"{a.machine} has these phases: {' '.join(PHASES[a.machine])}")
    here = os.environ.get("LIVE_TEST_OS") or {"Darwin": "mac", "Linux": "metro-linux", "Windows": "metro-win"}.get(platform.system())
    if here != a.machine:
        ap.error(f"this is not {a.machine}")
    st = Status(a.machine, a.phase)
    plan = globals()["phase_" + a.phase](st, a)
    st.begin([(n, e) for n, e, _ in plan])
    print(f"Progress page: {OUT / 'status.html'}", flush=True)
    state = "fail"
    try:
        for name, _, run in plan:
            st.set(name, "running", "")
            try:
                st.set(name, "pass", run() or "")
            except Exception as e:
                st.set(name, "fail", e if isinstance(e, Stop) else f"{type(e).__name__}: {e}")
                if name not in CARRY_ON:
                    raise Stop(name)
        state = "pass"
    except Stop:
        pass
    except KeyboardInterrupt:
        print("interrupted", flush=True)
    finally:
        state = st.finish(state)
    print("PHASE PASSED" if state == "pass" else f"PHASE FAILED (logs in {OUT})", flush=True)
    return 0 if state == "pass" else 1


# A failure here is a result, and the steps after it still mean something.
CARRY_ON = {"Speed, chain", "Speed, star", "Six-turn chat", "Chat while metro-linux restarts", "Same answers",
            "A machine is missing", "Own shard switched off", "Still announcing all blocks", "Signed records",
            "No crashes in the logs", "Clean install, then Ctrl-C", "Same answer as before"}

if __name__ == "__main__":
    sys.exit(main())
