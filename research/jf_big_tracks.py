#!/usr/bin/env python3
"""Find the largest audio tracks (read-only) — used to widen the fetch window
for the now-playing desync live test. Usage: jf_big_tracks.py [n]"""
import json
import os
import sys
import urllib.request
from urllib.parse import urlencode

env = {}
for line in open(os.path.expanduser("~/Quark/.env")):
    line = line.strip()
    if "=" in line and not line.startswith("#"):
        k, v = line.split("=", 1)
        v = v.strip()
        if len(v) >= 2 and v[0] == v[-1] and v[0] in ("\"", "'"):
            v = v[1:-1]
        env[k.strip()] = v
base = env["JELLYFIN_URL"].rstrip("/")


def hdr(tok=None):
    h = 'MediaBrowser Client="bigtracks", Device="Linux", DeviceId="v3", Version="0.1"'
    if tok:
        h += ', Token="' + tok + '"'
    return h


def req(method, path, body=None, tok=None):
    r = urllib.request.Request(
        base + path, method=method,
        data=json.dumps(body).encode() if body else None,
        headers={"Content-Type": "application/json", "Authorization": hdr(tok)})
    with urllib.request.urlopen(r, timeout=60) as resp:
        return json.loads(resp.read() or b"null")


auth = req("POST", "/Users/AuthenticateByName",
           {"Username": env["JELLYFIN_USERNAME"], "Pw": env["JELLYFIN_PASSWORD"]})
tok, uid = auth["AccessToken"], auth["User"]["Id"]
n = int(sys.argv[1]) if len(sys.argv) > 1 else 5
q = urlencode({"Recursive": "true", "IncludeItemTypes": "Audio",
               "Fields": "MediaSources", "SortBy": "SortName", "Limit": "10000"})
items = req("GET", "/Users/" + uid + "/Items?" + q, tok=tok)["Items"]
sized = []
for it in items:
    size = sum(s.get("Size") or 0 for s in it.get("MediaSources", []))
    sized.append((size, it["Id"], it["Name"], it.get("Album", "")))
sized.sort(reverse=True)
for size, iid, name, album in sized[:n]:
    print(f"{size/1048576:8.1f} MB  {iid}  {name}  [{album}]")