#!/usr/bin/env python3
"""Minimal Cross Commander plugin in Python (protocol v1).

Shows how little a plugin needs: read JSON lines from stdin, answer on
stdout. Its package is this folder (plugin.json runs it with python3);
try it next to the built-in local plugin:

    XCMD_PLUGIN_PATH=examples/plugins/listdir cargo run

This example handles requests one at a time (no streaming in parallel, no
cancellation) to stay short; see crates/xcmd-protocol/README.md for the full contract.
"""
import json
import os
import sys


# The plugin decides the columns; xcmd formats the raw values by type.
COLUMNS = [
    {"key": "name", "label": "Name", "type": "name"},
    {"key": "ext", "label": "Ext", "type": "ext"},
    {"key": "size", "label": "Size", "type": "size"},
    {"key": "modified", "label": "Modified", "type": "datetime"},
]


def send(msg):
    sys.stdout.write(json.dumps(msg, separators=(",", ":")) + "\n")
    sys.stdout.flush()


def normalize(path, base):
    """Resolve ~, a relative path against base, and . / .. components."""
    path = os.path.expanduser(path or os.sep)
    if not os.path.isabs(path):
        if not base:
            return None
        path = os.path.join(base, path)
    return os.path.normpath(path)


def list_dir(rid, path, base):
    path = normalize(path, base)
    if path is None:
        send({"id": rid, "type": "error", "code": "invalid_path", "message": "Not a full path"})
        return
    parent = os.path.dirname(path.rstrip(os.sep)) or os.sep
    parent = None if parent == path else parent
    # Tell xcmd the normalized path before any items.
    send({"id": rid, "type": "location", "path": path, "parent": parent})
    try:
        it = os.scandir(path)
    except FileNotFoundError:
        send({"id": rid, "type": "error", "code": "not_found", "message": "Folder not found"})
        return
    except PermissionError:
        send({"id": rid, "type": "error", "code": "access_denied", "message": "Access denied"})
        return
    except OSError as e:
        send({"id": rid, "type": "error", "message": e.strerror or str(e)})
        return
    batch = []
    with it:
        for de in it:
            try:
                st = de.stat()
                is_dir = de.is_dir()
            except OSError:
                st, is_dir = None, False
            item = {"n": de.name, "k": "d" if is_dir else "f"}
            if st is not None:
                # Values of the inline columns, in declared order: [size, modified].
                item["v"] = [None if is_dir else st.st_size, int(st.st_mtime)]
            if de.name.startswith("."):
                item["h"] = True
            batch.append(item)
            if len(batch) >= 256:
                send({"id": rid, "type": "items", "items": batch})
                batch = []
    if batch:
        send({"id": rid, "type": "items", "items": batch})
    send({"id": rid, "type": "done", "path": path, "parent": parent})


def main():
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        req = json.loads(line)
        rid, op = req.get("id"), req.get("op")
        if op == "hello":
            send({"id": rid, "type": "hello", "name": "Python listdir", "version": "1.0", "protocol": 1,
                  "sep": os.sep, "home": os.path.expanduser("~"), "local": True,
                  "columns": COLUMNS})
        elif op == "list":
            list_dir(rid, req.get("path", ""), req.get("base"))
        elif op == "cancel":
            pass  # requests here finish synchronously
        else:
            send({"id": rid, "type": "error", "code": "unsupported",
                  "message": f"unsupported operation {op!r}"})


if __name__ == "__main__":
    main()
