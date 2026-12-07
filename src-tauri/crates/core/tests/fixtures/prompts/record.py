#!/usr/bin/env python3
"""Records a real agent's PTY output (as the xshell Daemon starts it) while a script of
inputs runs; names cut points. Output: <out>.chunks.jsonl ({t, b64} per read, {t, in}, {t, cut})."""
import base64, json, os, pty, select, signal, struct, sys, time, fcntl, termios

def clean_env(extra):
    env = {k: v for k, v in os.environ.items()
           if not (k.startswith("CLAUDE") or k == "AI_AGENT" or k.startswith("XSHELL") or k.startswith("XDG_")
                   or k in ("TERM_PROGRAM", "SSH_ORIGINAL_COMMAND"))}
    env.update(TMPDIR="/tmp", TERM="xterm-256color", COLORTERM="truecolor", TERM_PROGRAM="xshell.sh",
               HOME=os.path.expanduser("~"))
    env.update(extra)
    return env

def main():
    spec = json.load(open(sys.argv[1]))
    out = sys.argv[2]
    cols, rows = spec.get("cols", 100), spec.get("rows", 30)
    env = clean_env(spec.get("env", {}))
    os.makedirs(spec["cwd"], exist_ok=True)
    pid, fd = pty.fork()
    if pid == 0:
        os.chdir(spec["cwd"])
        os.execvpe(spec["argv"][0], spec["argv"], env)
    fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))
    log = open(out + ".chunks.jsonl", "w")
    t0 = time.time()
    buf = bytearray()
    last_out = [time.time()]
    def pump(secs):
        end = time.time() + secs
        while time.time() < end:
            r, _, _ = select.select([fd], [], [], 0.05)
            if r:
                try:
                    b = os.read(fd, 65536)
                except OSError:
                    return False
                if not b:
                    return False
                buf.extend(b)
                last_out[0] = time.time()
                log.write(json.dumps({"t": round(time.time() - t0, 3), "b64": base64.b64encode(b).decode()}) + "\n")
                log.flush()
        return True
    def quiet(q=1.5, cap=60):
        end = time.time() + cap
        while time.time() < end:
            pump(0.2)
            if time.time() - last_out[0] >= q:
                return
    for step in spec["steps"]:
        k = step[0]
        if k == "sleep":
            pump(step[1])
        elif k == "quiet":
            quiet(*(step[1:] or []))
        elif k == "send":
            data = step[1].encode()
            os.write(fd, data)
            log.write(json.dumps({"t": round(time.time() - t0, 3), "in": step[1]}) + "\n")
        elif k == "cut":
            log.write(json.dumps({"t": round(time.time() - t0, 3), "cut": step[1], "offset": len(buf)}) + "\n")
            print(f"cut {step[1]} at {len(buf)} bytes, t={time.time()-t0:.1f}", flush=True)
        elif k == "trust":
            pump(4)
            if b"confirm" in bytes(buf) and b"trust" in bytes(buf):
                os.write(fd, b"\x1b[B"); pump(0.5); os.write(fd, b"\r"); pump(3)
                print("trust answered", flush=True)
        elif k == "waitbytes":
            end = time.time() + step[2]
            start = len(buf) if len(step) < 4 else 0
            while time.time() < end and step[1].encode() not in bytes(buf[start:]):
                pump(0.2)
    os.kill(pid, signal.SIGTERM)
    pump(1)
    try:
        os.kill(pid, signal.SIGKILL)
    except ProcessLookupError:
        pass
    open(out + ".raw", "wb").write(bytes(buf))

main()
