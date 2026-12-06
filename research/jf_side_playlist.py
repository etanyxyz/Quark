#!/usr/bin/env python3
"""Create/delete a playlist directly in Jellyfin (two-way sync test).
Usage: jf_side_playlist.py create <name> | delete <name>"""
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
    h = 'MediaBrowser Client="jfsidetest", Device="Linux", DeviceId="v2", Version="0.1"'
    if tok:
        h += ', Token="' + tok + '"'
    return h


def req(method, path, body=None, tok=None):
    r = urllib.request.Request(
        base + path, method=method,
        data=json.dumps(body).encode() if body else None,
        headers={"Content-Type": "application/json", "Authorization": hdr(tok)})
    with urllib.request.urlopen(r, timeout=60) as resp:
        raw = resp.read()
        return json.loads(raw) if raw.strip() else None


auth = req("POST", "/Users/AuthenticateByName",
           {"Username": env["JELLYFIN_USERNAME"], "Pw": env["JELLYFIN_PASSWORD"]})
tok, uid = auth["AccessToken"], auth["User"]["Id"]
cmd, name = sys.argv[1], sys.argv[2]
q = urlencode({"Recursive": "true", "IncludeItemTypes": "Playlist"})
pls = req("GET", "/Users/" + uid + "/Items?" + q, tok=tok)["Items"]
if cmd == "create":
    v = req("POST", "/Playlists", {"Name": name, "Ids": [], "UserId": uid,
                                   "MediaType": "Audio", "IsPublic": False}, tok=tok)
    print("created in Jellyfin:", name, v["Id"])
elif cmd == "delete":
    match = [p for p in pls if p["Name"] == name]
    if not match:
        print("not found:", name)
        sys.exit(1)
    req("DELETE", "/Items/" + match[0]["Id"], tok=tok)
    print("deleted in Jellyfin:", name)