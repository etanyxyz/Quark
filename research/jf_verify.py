#!/usr/bin/env python3
"""Read-only Jellyfin verification helper for playlist sync tests.
Usage: jf_verify.py list | tracks <playlist-id-prefix>
Credentials from the repo .env (never printed)."""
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
    h = 'MediaBrowser Client="verify", Device="Linux", DeviceId="v1", Version="0.1"'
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

cmd = sys.argv[1] if len(sys.argv) > 1 else "list"
q = urlencode({"Recursive": "true", "IncludeItemTypes": "Playlist", "Fields": "ItemCounts"})
pls = req("GET", "/Users/" + uid + "/Items?" + q, tok=tok)["Items"]
if cmd == "list":
    print("playlists:", [(p["Name"], p["Id"], p.get("RecursiveItemCount")) for p in pls])
elif cmd == "tracks":
    pref = sys.argv[2]
    match = [p for p in pls if p["Id"].startswith(pref)]
    if not match:
        print("no playlist matching", pref)
        sys.exit(1)
    pid = match[0]["Id"]
    q = urlencode({"userId": uid, "Fields": "MediaSources"})
    items = req("GET", f"/Playlists/{pid}/Items?" + q, tok=tok)["Items"]
    print(f"{match[0]['Name']} ({len(items)} tracks):")
    for it in items:
        print("  ", it["Name"], "| entry:", it.get("PlaylistItemId", "")[:8])