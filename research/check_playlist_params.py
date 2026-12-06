#!/usr/bin/env python3
"""Dump this server's playlist endpoint params + a playlist item's entry id field."""
import json
import os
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
    h = 'MediaBrowser Client="measure", Device="Linux", DeviceId="m3", Version="0.1"'
    if token:
        h += ', Token="' + token + '"'
    return h


def req(method, path, body=None, token=None):
    r = urllib.request.Request(
        base + path, method=method,
        data=json.dumps(body).encode() if body else None,
        headers={"Content-Type": "application/json", "Authorization": hdr(token)})
    with urllib.request.urlopen(r, timeout=60) as resp:
        return json.loads(resp.read() or b"null")


auth = req("POST", "/Users/AuthenticateByName",
           {"Username": env["JELLYFIN_USERNAME"], "Pw": env["JELLYFIN_PASSWORD"]})
tok, uid = auth["AccessToken"], auth["User"]["Id"]

spec = req("GET", "/api-docs/openapi.json", token=tok)
for p, m in [("/Playlists/{playlistId}/Items", "post"),
             ("/Playlists/{playlistId}/Items", "delete"),
             ("/Playlists/{playlistId}/Items", "get"),
             ("/Playlists/{playlistId}", "post")]:
    op = spec["paths"][p][m]
    params = [(x["name"], x["in"], x.get("required", False)) for x in op.get("parameters", [])]
    print(m.upper(), p, "params:", params)
    rb = op.get("requestBody", {})
    if rb:
        print("   body schema:", json.dumps(rb)[:160])

# existing playlist: what does an item look like (entry id field)?
q = urlencode({"Recursive": "true", "IncludeItemTypes": "Playlist", "Limit": "1"})
pls = req("GET", "/Users/" + uid + "/Items?" + q, token=tok)["Items"]
if pls:
    pid = pls[0]["Id"]
    q = urlencode({"userId": uid, "Limit": "2", "Fields": "MediaSources"})
    items = req("GET", f"/Playlists/{pid}/Items?" + q, token=tok)["Items"]
    for it in items:
        keys = [k for k in it.keys() if "Playlist" in k or k in ("Id", "Name")]
        print("playlist item:", {k: (str(it[k])[:12]) for k in keys})