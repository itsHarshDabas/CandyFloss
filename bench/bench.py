#!/usr/bin/env python3
"""Memory of CandyFloss next to graphical browsers, on the same real web pages.

The page set is real sites that work without JavaScript, so every browser shows
the same content. Each run starts the browser with N tabs, waits for the pages
to load and settle, then sums the proportional set size (PSS) of every process
the browser started. PSS counts shared memory once, so the sum is what the
browser really costs. CandyFloss runs inside a terminal emulator; only the
candyfloss process is counted, not the terminal.

Example (Linux, X display for the graphical browsers):
    bench.py --tabs 1 5 15 --runs 3 \
        --browser candyfloss="xterm -e ./target/release/candyfloss {urls}" \
        --browser chrome="google-chrome --no-sandbox --user-data-dir={profile} --no-first-run {urls}"

Only standard-library Python; Linux only (reads /proc).
"""

import argparse
import json
import os
import shlex
import shutil
import signal
import statistics
import subprocess
import tempfile
import time

PAGES = [
    "https://en.wikipedia.org/wiki/Cotton_candy",
    "https://news.ycombinator.com/",
    "https://www.rust-lang.org/",
    "https://archlinux.org/",
    "https://lite.cnn.com/",
    "https://en.wikipedia.org/wiki/Terminal_emulator",
    "https://docs.rs/",
    "https://www.bing.com/search?q=cotton+candy",
    "https://text.npr.org/",
    "https://en.wikipedia.org/wiki/Linux",
    "https://blog.rust-lang.org/",
    "https://lobste.rs/",
    "https://www.gnu.org/",
    "https://developer.mozilla.org/en-US/docs/Web/HTML",
    "https://en.wikipedia.org/wiki/Windows_Terminal",
]


def session_pids(sid):
    pids = []
    for name in os.listdir("/proc"):
        if not name.isdigit():
            continue
        try:
            with open(f"/proc/{name}/stat") as f:
                fields = f.read().rsplit(")", 1)[1].split()
            if int(fields[3]) == sid:
                pids.append(int(name))
        except (OSError, IndexError, ValueError):
            pass
    return pids


def descendants(root):
    """The process and everything under it (a terminal gives its child a new session)."""
    children = {}
    for name in os.listdir("/proc"):
        if not name.isdigit():
            continue
        try:
            with open(f"/proc/{name}/stat") as f:
                ppid = int(f.read().rsplit(")", 1)[1].split()[1])
            children.setdefault(ppid, []).append(int(name))
        except (OSError, IndexError, ValueError):
            pass
    out, todo = [], [root]
    while todo:
        p = todo.pop()
        out.append(p)
        todo.extend(children.get(p, []))
    return out


def comm(pid):
    try:
        with open(f"/proc/{pid}/comm") as f:
            return f.read().strip()
    except OSError:
        return ""


def pss_kb(pid):
    try:
        with open(f"/proc/{pid}/smaps_rollup") as f:
            for line in f:
                if line.startswith("Pss:"):
                    return int(line.split()[1])
    except OSError:
        pass
    return 0


def one_run(name, template, tabs, settle):
    urls = PAGES[:tabs] if tabs <= len(PAGES) else (PAGES * (tabs // len(PAGES) + 1))[:tabs]
    profile = tempfile.mkdtemp(prefix=f"bench-{name}-")
    cmd = template.replace("{profile}", profile).replace("{urls}", " ".join(shlex.quote(u) for u in urls))
    env = dict(os.environ, HOME=profile)
    proc = subprocess.Popen(cmd, shell=True, env=env, start_new_session=True,
                            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    try:
        time.sleep(settle)
        pids = sorted(set(session_pids(proc.pid)) | set(descendants(proc.pid)))
        # In a terminal emulator, count only the browser, not the terminal or shell.
        if name.startswith("candyfloss"):
            pids = [p for p in pids if comm(p) == "candyfloss"]
        total = sum(pss_kb(p) for p in pids)
        return {"memory_mb": round(total / 1024, 1), "processes": len(pids)}
    finally:
        try:
            for p in descendants(proc.pid):
                try:
                    os.kill(p, signal.SIGKILL)
                except ProcessLookupError:
                    pass
            os.killpg(proc.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        proc.wait()
        shutil.rmtree(profile, ignore_errors=True)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--tabs", type=int, nargs="+", default=[1, 5, 15])
    ap.add_argument("--runs", type=int, default=3)
    ap.add_argument("--settle", type=float, default=25.0, help="seconds to wait after launch")
    ap.add_argument("--browser", action="append", required=True, help="name=command template")
    ap.add_argument("--json", help="write results here")
    args = ap.parse_args()

    results = []
    for spec in args.browser:
        name, _, template = spec.partition("=")
        for tabs in args.tabs:
            runs = [one_run(name, template, tabs, args.settle) for _ in range(args.runs)]
            mem = statistics.median(r["memory_mb"] for r in runs)
            row = {"browser": name, "tabs": tabs, "memory_mb": mem,
                   "runs": [r["memory_mb"] for r in runs], "processes": runs[-1]["processes"]}
            print(json.dumps(row), flush=True)
            results.append(row)
    if args.json:
        with open(args.json, "w") as f:
            json.dump(results, f, indent=2)


if __name__ == "__main__":
    main()
