"""What qsql-server says and does about --memory-budget.
    python budget_server.py <exe> <new base dir>"""
import json, os, socket, subprocess, sys, time, urllib.request

exe, base = sys.argv[1], sys.argv[2]
os.makedirs(base)


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def call(port, method, path, body=None):
    req = urllib.request.Request(f"http://127.0.0.1:{port}{path}", method=method, data=None if body is None else json.dumps(body).encode())
    req.add_header("Content-Type", "application/json")
    with urllib.request.urlopen(req, timeout=30) as r:
        return json.loads(r.read())


for n, flag in enumerate([[], ["--memory-budget", "64M"], ["--memory-budget", "268435456"], ["--memory-budget", "1.5G"], ["--memory-budget", "unlimited"], ["--memory-budget", "0"]]):
    d, port = os.path.join(base, f"d{n}"), free_port()
    log = os.path.join(base, f"out{n}.txt")
    with open(log, "w") as out:
        proc = subprocess.Popen([exe, "--data-dir", d, "--port", str(port), *flag], stdout=out, stderr=out)
    try:
        t0 = time.time()
        while True:
            try:
                socket.create_connection(("127.0.0.1", port), timeout=0.2).close()
                break
            except OSError:
                if proc.poll() is not None or time.time() - t0 > 20:
                    break
                time.sleep(0.05)
        if proc.poll() is not None:
            print(flag, "-> ended with code", proc.returncode, "|", open(log).read().strip()[:200])
            continue
        budgets = []
        for name in ("one", "two"):
            call(port, "POST", f"/db/{name}", {"dim": 0})
            call(port, "POST", f"/db/{name}/sql", {"sql": "CREATE TABLE t (id INTEGER PRIMARY KEY, body TEXT); INSERT INTO t VALUES (1, '颱風')"})
            budgets.append(call(port, "GET", f"/db/{name}/status")["storage"]["memory_budget"])
        line = open(log).readline().strip()
        print(flag, "-> first line ends:", line.split(", data in ")[1].split(", ", 1)[1] if ", memory budget" in line else f"(nothing about a budget: {line[:60]})", "| status of two databases:", budgets)
    finally:
        if proc.poll() is None:
            subprocess.run(["taskkill", "/F", "/T", "/PID", str(proc.pid)], capture_output=True)
            proc.wait()
for flag in (["--memory-budget", "lots"], ["--memory-budget", "2T"], ["--memory-budget", "-5"], ["--memory-budget", ""], ["--memory-budget"]):
    d = os.path.join(base, "bad")
    try:
        r = subprocess.run([exe, "--data-dir", d, "--port", str(free_port()), *flag], capture_output=True, text=True, timeout=8)
        print(flag, "-> code", r.returncode, "| stderr:", r.stderr.strip()[:230].replace("\n", " / "), "| stdout:", r.stdout.strip()[:80])
    except subprocess.TimeoutExpired:      # run() has ended the server it waited for
        print(flag, "-> STARTED (no refusal)")
print("data directory of the refused starts exists:", os.path.exists(os.path.join(base, "bad")))
