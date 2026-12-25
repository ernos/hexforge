#!/usr/bin/env python3
import json
import os
import sys


def sidecar_path(file_path):
    if not file_path:
        return None
    return file_path + ".hexforge-comments.json"


def load_comments(file_path):
    path = sidecar_path(file_path)
    if not path or not os.path.exists(path):
        return {}
    try:
        with open(path, "r", encoding="utf-8") as f:
            data = json.load(f)
        if isinstance(data, dict):
            # normalize keys to str(offset)
            out = {}
            for k, v in data.items():
                try:
                    off = int(k, 0) if isinstance(k, str) else int(k)
                except Exception:
                    continue
                if isinstance(v, str) and v != "":
                    out[str(off)] = v
            return out
    except Exception:
        return {}
    return {}


def save_comments(file_path, comments):
    path = sidecar_path(file_path)
    if not path:
        return False
    tmp = path + ".tmp"
    with open(tmp, "w", encoding="utf-8") as f:
        json.dump(comments, f, indent=2, sort_keys=True)
        f.write("\n")
    os.replace(tmp, path)
    return True


def respond(req_id, ok=True, **fields):
    msg = {"id": req_id, "ok": ok}
    msg.update(fields)
    sys.stdout.write(json.dumps(msg, ensure_ascii=False) + "\n")
    sys.stdout.flush()


def handle(req):
    req_id = req.get("id")
    op = req.get("op")
    file_path = req.get("file")

    if op == "hello":
        respond(req_id, ok=True, name="Comments", version="0.1.0",
                capabilities=["inspect", "commands", "annotations", "analyze"])
        return True

    if op == "shutdown":
        respond(req_id, ok=True, message="bye")
        return False

    if op == "inspect":
        offset = req.get("offset")
        comments = load_comments(file_path)
        key = str(offset)
        fields = []
        if key in comments:
            fields.append({"label": "Comment", "value": comments[key]})
        else:
            fields.append({"label": "Comment", "value": "(none) — press ; to add"})
        respond(req_id, ok=True, fields=fields)
        return True

    if op == "list_commands":
        respond(req_id, ok=True, commands=[
            {"id": "add_comment", "name": "Add/Edit Comment", "description": "Set a comment at the current caret (uses arg as text)"},
            {"id": "delete_comment", "name": "Delete Comment", "description": "Delete comment at the current caret"},
            {"id": "clear_comments", "name": "Clear All Comments", "description": "Delete all comments for this file"},
        ])
        return True

    if op == "invoke_command":
        command = req.get("command")
        offset = req.get("offset")
        arg = req.get("arg")
        comments = load_comments(file_path)
        if command == "add_comment":
            text = arg if isinstance(arg, str) else ""
            if text == "":
                respond(req_id, ok=False, error="add_comment requires 'arg' (comment text)")
                return True
            comments[str(offset)] = text
            save_comments(file_path, comments)
            respond(req_id, ok=True, message=f"Comment set at 0x{offset:X}",
                    annotations=[{"offset": offset, "length": 1, "comment": text}])
            return True
        if command == "delete_comment":
            key = str(offset)
            if key in comments:
                del comments[key]
                save_comments(file_path, comments)
                respond(req_id, ok=True, message=f"Comment deleted at 0x{offset:X}")
            else:
                respond(req_id, ok=True, message=f"No comment at 0x{offset:X}")
            return True
        if command == "clear_comments":
            save_comments(file_path, {})
            respond(req_id, ok=True, message="All comments cleared")
            return True
        respond(req_id, ok=False, error=f"unknown command: {command}")
        return True

    if op == "get_annotations":
        start = req.get("start", 0)
        end = req.get("end", 0)
        comments = load_comments(file_path)
        annotations = []
        for k, v in comments.items():
            try:
                off = int(k)
            except Exception:
                continue
            if start <= off <= end:
                annotations.append({"offset": off, "length": 1, "comment": v})
        annotations.sort(key=lambda a: a["offset"])
        respond(req_id, ok=True, annotations=annotations)
        return True

    if op == "set_annotation":
        offset = req.get("offset")
        comment = req.get("comment", "")
        if offset is None:
            respond(req_id, ok=False, error="missing offset")
            return True
        comments = load_comments(file_path)
        key = str(offset)
        if comment == "":
            comments.pop(key, None)
            save_comments(file_path, comments)
            respond(req_id, ok=True, message=f"Comment removed at 0x{offset:X}")
        else:
            comments[key] = comment
            save_comments(file_path, comments)
            respond(req_id, ok=True, message=f"Comment set at 0x{offset:X}",
                    annotations=[{"offset": offset, "length": 1, "comment": comment}])
        return True

    if op == "analyze":
        comments = load_comments(file_path)
        annotations = []
        bookmarks = []
        for k, v in comments.items():
            try:
                off = int(k)
            except Exception:
                continue
            annotations.append({"offset": off, "length": 1, "comment": v, "label": v})
            bookmarks.append(off)
        annotations.sort(key=lambda a: a["offset"])
        bookmarks.sort()
        respond(req_id, ok=True, message=f"{len(annotations)} comment(s)", annotations=annotations, bookmarks=bookmarks)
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
            sys.stdout.write(json.dumps({"id": None, "ok": False, "error": f"invalid json: {e}"}) + "\n")
            sys.stdout.flush()
            continue
        try:
            keep_going = handle(req)
        except Exception as e:
            respond(req.get("id"), ok=False, error=str(e))
            keep_going = True
        if not keep_going:
            break


if __name__ == "__main__":
    main()
