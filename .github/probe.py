import subprocess, threading, time, json, os
D = r"C:\Program Files\MPV Player"
BASE = ["--no-config","--idle=yes","--keep-open=yes","--force-window=no","--osc=no","--osd-level=0",
 "--vo=kitty","--vo-kitty-alt-screen=no","--vo-kitty-config-clear=no","--vo-kitty-use-shm=no",
 "--vo-kitty-cols=1","--vo-kitty-rows=1","--vo-kitty-left=1","--vo-kitty-top=1","--sws-scaler=bilinear","--sws-fast=yes",
 "--vo-kitty-width=640","--vo-kitty-height=360"]
def run(name, exe, extra, flags, drop=()):
    pipe = r"\\.\pipe\probe-%s" % name
    args = [os.path.join(D, exe)] + [a for a in BASE if a not in drop] + extra + ["--input-ipc-server=" + pipe, "--log-file=%s.log" % name]
    p = subprocess.Popen(args, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, creationflags=flags)
    n = [0, b""]
    def rd():
        while True:
            d = p.stdout.read1(1 << 16)
            if not d: break
            n[0] += len(d); n[1] = n[1] or d[:80]
    threading.Thread(target=rd, daemon=True).start()
    said = []
    def ctl():
        t = time.time()
        while True:
            try: f = open(pipe, "r+b", buffering=0); break
            except OSError as e:
                if time.time() - t > 6: said.append("no pipe %r" % e); return
                time.sleep(.05)
        for i, c in enumerate([["request_log_messages","error"],["get_property","mpv-version"],["loadfile", os.path.abspath("bbb.mp4")]] + [["get_property", x] for x in ("time-pos","duration","current-vo","vo-configured")] * 2):
            f.write(json.dumps({"command": c, "request_id": i + 1}).encode() + b"\n")
            b = b""
            while True:
                while b"\n" not in b: b += f.read(1) or b"\n"
                line, b = b.split(b"\n", 1); said.append(line.decode()[:160])
                if '"request_id":%d' % (i + 1) in said[-1] and '"event"' not in said[-1]: break
            time.sleep(.5)
    threading.Thread(target=ctl, daemon=True).start()
    time.sleep(8)
    print("=====", name, "stdout bytes", n[0], n[1], "exit", p.poll())
    for s in said: print("   ", s)
    p.kill(); time.sleep(.5)
    try:
        for l in open("%s.log" % name, errors="replace").read().splitlines():
            if any(k in l for k in ("vo/", "[e]", "[f]", "ipc", "[w]", "VO:", "terminal")): print("   log", l[:180])
    except OSError as e: print(e)
CNW = 0x08000000
run("asis", "mpv.exe", ["--no-terminal"], CNW)
run("term", "mpv.exe", ["--input-terminal=no"], CNW)
run("com", "mpv.com", ["--no-terminal"], CNW)
