#!/usr/bin/env python3
"""Read-only checks: server version, ArtistItems field, playlist write API shape.
Credentials from the repo .env (never printed). Run in the sandbox."""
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
    h = 'MediaBrowser Client="measure", Device="Linux", DeviceId="m2", Version="0.1"'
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


info = req("GET", "/System/Info/Public")
print("server:", info.get("ProductName"), info.get("Version"))

auth = req("POST", "/Users/AuthenticateByName",
           {"Username": env["JELLYFIN_USERNAME"], "Pw": env["JELLYFIN_PASSWORD"]})
tok, uid = auth["AccessToken"], auth["User"]["Id"]

# ArtistItems field on a track listing
q = urlencode({"Recursive": "true", "IncludeItemTypes": "Audio", "Limit": "2",
               "Fields": "MediaSources,PrimaryImageAspectRatio,ArtistItems",
               "SortBy": "SortName"})
items = req("GET", "/Users/" + uid + "/Items?" + q, token=tok)["Items"]
for it in items:
    print("track:", it["Name"], "| AlbumId:", it.get("AlbumId"),
          "| ArtistItems:", [(a.get("Name"), a.get("Id")[:8]) for a in it.get("ArtistItems", [])])

# Playlist listing shape (read-only)
q = urlencode({"Recursive": "true", "IncludeItemTypes": "Playlist",
               "Fields": "ItemCounts", "Limit": "5"})
pls = req("GET", "/Users/" + uid + "/Items?" + q, token=tok)["Items"]
print("playlists:", [(p["Name"], p["Id"][:8], p.get("RecursiveItemCount")) for p in pls])

# OpenAPI spec: confirm playlist write endpoints exist on THIS server
spec = req("GET", "/api-docs/openapi.json", token=tok)
for p in ["/Playlists", "/Playlists/{playlistId}/Items", "/Playlists/{playlistId}", "/Items/{itemId}"]:
    ops = spec.get("paths", {}).get(p, {})
    print(p, "->", sorted(ops.keys()))
body = spec.get("paths", {}).get("/Playlists", {}).get("post", {}).get("requestBody", {})
print("create body ref:", json.dumps(body)[:200])
# resolve CreatePlaylistDto schema
schemas = spec.get("components", {}).get("schemas", {})
for name in schemas:
    if "CreatePlaylist" in name:
        print(name, "props:", sorted(schemas[name].get("properties", {}).keys()))