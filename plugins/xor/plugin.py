#!/usr/bin/env python3
import json
import sys


def respond(req_id, ok=True, **fields):
    msg = {"id": req_id, "ok": ok}
    msg.update(fields)
    sys.stdout.write(json.dumps(msg, ensure_ascii=False) + "\n")
    sys.stdout.flush()


def xor_hex(hex_str, key=0xFF):
    raw = bytes.fromhex(hex_str)
    return bytes(b ^ key for b in raw).hex().upper()


def handle(req):
    req_id = req.get("id")
    op = req.get("op")

    if op == "hello":
        respond(req_id, ok=True, name="XOR Transform", version="0.1.0",
                capabilities=["transform", "commands", "inspect"])
        return True
    if op == "shutdown":
        respond(req_id, ok=True)
        return False
    if op == "inspect":
        sel = req.get("selection_start")
        end = req.get("selection_end")
        if sel is not None and end is not None and end >= sel:
            length = end - sel + 1
            respond(req_id, ok=True, fields=[
                {"label": "Selection length", "value": str(length)},
                {"label": "XOR preview", "value": "Run Transform Selection (Plugin) to XOR with 0xFF"},
            ])
        else:
            respond(req_id, ok=True, fields=[{"label": "XOR", "value": "select bytes to transform"}])
        return True
    if op == "list_commands":
        respond(req_id, ok=True, commands=[
            {"id": "xor_ff", "name": "XOR selection with 0xFF", "description": "Invert all bits in selection"},
        ])
        return True
    if op == "invoke_command":
        command = req.get("command")
        hex_in = req.get("selection_hex")
        start = req.get("selection_start")
        if command != "xor_ff":
            respond(req_id, ok=False, error=f"unknown command: {command}")
            return True
        if not hex_in or start is None:
            respond(req_id, ok=False, error="select bytes first")
            return True
        out = xor_hex(hex_in, 0xFF)
        respond(req_id, ok=True, message="XOR 0xFF applied",
                edits=[{"offset": start, "hex": out}])
        return True
    if op == "transform_selection":
        hex_in = req.get("bytes_hex", "")
        if hex_in == "":
            respond(req_id, ok=False, error="no bytes")
            return True
        respond(req_id, ok=True, bytes_hex=xor_hex(hex_in, 0xFF))
        return True

    respond(req_id, ok=False, error=f"unsupported op: {op}")
    return True


def main():
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        try:
            req = json.loads(line)
        except Exception as e:
            sys.stdout.write(json.dumps({"id": None, "ok": False, "error": str(e)}) + "\n")
            sys.stdout.flush()
            continue
        try:
            if not handle(req):
                break
        except Exception as e:
            respond(req.get("id"), ok=False, error=str(e))


if __name__ == "__main__":
    main()
