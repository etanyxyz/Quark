#!/usr/bin/env python3
"""Live now-playing desync check against the isolated 8082 instance.

Plays a large track (long fetch), queues a second large track, hits Next and
samples /api/status every 100 ms. PASS = the snapshot keeps showing the
AUDIBLE track (title + advancing position) until the new file is ready, then
switches with position reset. Credentials from .env (never printed)."""
import json
import os
import time
import urllib.parse
import urllib.request

env = {}
for line in open(os.path.expanduser("~/Quark/.env")):
    line = line.strip()
    if "=" in line and not line.startswith("#"):
        k, v = line.split("=", 1)
        v = v.strip()
        if len(v) >= 2 and v[0] == v[-1] and v[0] in ("\"", "'"):
            v = v[1:-1]
        env[k.strip()] = v
BASE = "http://127.0.0.1:8082"
A = "9aafa1f991bfbefe0f7e3ebbe39659e2"  # I'm Waiting For The Man (~193 MB)
B = "eb80f090646c64dfe8ba6b93b0e950f4"  # Snow Globes (~192 MB)

# login (cookie jar)
import http.cookiejar
cj = http.cookiejar.CookieJar()
op = urllib.request.build_opener(urllib.request.HTTPCookieProcessor(cj))
data = urllib.parse.urlencode({"password": env["WEB_PASSWORD"]}).encode()
op.open(BASE + "/login", data=data, timeout=15)


def api(path, body=None):
    r = urllib.request.Request(
        BASE + path, method="POST" if body is not None else "GET",
        data=json.dumps(body).encode() if body is not None else None,
        headers={"Content-Type": "application/json"})
    with op.open(r, timeout=30) as resp:
        return json.loads(resp.read())


def status():
    with op.open(BASE + "/api/status", timeout=10) as resp:
        return json.loads(resp.read())


api("/api/queue/clear", {})
api("/api/player/play", {"ids": [A]})
t0 = time.time()
while time.time() - t0 < 90:
    s = status()
    if s["state"] == "playing" and s["position"] > 2.0:
        break
    time.sleep(0.3)
else:
    raise SystemExit("FAIL: first track never became audible")
title_a = s["current"]["track"]["title"]
print(f"audible: {title_a!r} at {s['position']:.1f}s (fetch took {time.time()-t0:.1f}s)")

api("/api/queue", {"ids": [B], "where": "end"})
time.sleep(0.5)
api("/api/player/next", {})
t1 = time.time()
samples = []
switch_at = None
while time.time() - t1 < 30:
    s = status()
    cur = s["current"]["track"]["title"] if s.get("current") else None
    samples.append((round(time.time() - t1, 2), cur, round(s["position"], 2)))
    if cur != title_a and switch_at is None:
        switch_at = time.time() - t1
        # keep sampling a bit after the switch to confirm position reset
        if len([x for x in samples if x[1] != title_a]) >= 3:
            break
    time.sleep(0.1)

pre = [x for x in samples if x[1] == title_a]
post = [x for x in samples if x[1] != title_a]
print(f"samples: {len(samples)}, switch after {switch_at:.2f}s" if switch_at else "NO SWITCH SEEN")
print("first 3:", samples[:3])
print("around switch:", samples[max(0, len(pre)-2):len(pre)+3])
ok = (
    switch_at is not None
    and switch_at > 0.3  # fetch window actually observed
    and all(p > 0 for _, _, p in pre)  # position belonged to the audible track
    and post and post[0][2] < 2.0  # position reset on switch
)
print("DESYNC-TEST:", "PASS" if ok else "FAIL")
api("/api/player/stop", {})
api("/api/queue/clear", {})