#!/usr/bin/env python3
"""Read-only Jellyfin cost measurement for the library-view redesign.

Counts, paged vs full-fetch latency/payload, and NameStartsWith support.
Credentials come from the repo .env (never printed). Run in the sandbox:
    python3 research/measure_jellyfin.py
"""
import json
import os
import time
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


def hdr(token=None):
    h = 'MediaBrowser Client="measure", Device="Linux", DeviceId="m1", Version="0.1"'
    if token:
        h += ', Token="' + token + '"'
    return h


def req(method, path, body=None, token=None):
    r = urllib.request.Request(
        base + path, method=method,
        data=json.dumps(body).encode() if body else None,
        headers={"Content-Type": "application/json", "Authorization": hdr(token)})
    t0 = time.time()
    with urllib.request.urlopen(r, timeout=180) as resp:
        data = resp.read()
    return time.time() - t0, data


dt, data = req("POST", "/Users/AuthenticateByName",
               {"Username": env["JELLYFIN_USERNAME"], "Pw": env["JELLYFIN_PASSWORD"]})
auth = json.loads(data)
tok, uid = auth["AccessToken"], auth["User"]["Id"]
print(f"auth: {dt*1000:.0f} ms")


def q(params):
    return "/Users/" + uid + "/Items?" + urlencode(params)


common = {"Recursive": "true", "SortBy": "SortName", "SortOrder": "Ascending"}
for kind, fields in [("MusicArtist", "PrimaryImageAspectRatio"),
                     ("MusicAlbum", "ItemCounts,PrimaryImageAspectRatio"),
                     ("Playlist", "ItemCounts")]:
    p = dict(common, IncludeItemTypes=kind, Fields=fields, Limit="0")
    dt, data = req("GET", q(p), token=tok)
    print(f"count {kind}: {json.loads(data)['TotalRecordCount']}  ({dt*1000:.0f} ms)")

for kind, fields in [("MusicArtist", "PrimaryImageAspectRatio"),
                     ("MusicAlbum", "ItemCounts,PrimaryImageAspectRatio")]:
    p = dict(common, IncludeItemTypes=kind, Fields=fields, Limit="30", StartIndex="0")
    dt, data = req("GET", q(p), token=tok)
    print(f"page30 {kind}: {dt*1000:.0f} ms, {len(data)/1024:.0f} KiB")
    p = dict(common, IncludeItemTypes=kind, Fields=fields, Limit="100000", StartIndex="0")
    dt, data = req("GET", q(p), token=tok)
    items = json.loads(data).get("Items", [])
    print(f"ALL {kind}: {dt*1000:.0f} ms, {len(data)/1024:.0f} KiB, items={len(items)}")

p = dict(common, IncludeItemTypes="MusicArtist", Fields="PrimaryImageAspectRatio",
         Limit="0", NameStartsWith="A")
dt, data = req("GET", q(p), token=tok)
print(f"NameStartsWith=A: count={json.loads(data)['TotalRecordCount']} ({dt*1000:.0f} ms)")
