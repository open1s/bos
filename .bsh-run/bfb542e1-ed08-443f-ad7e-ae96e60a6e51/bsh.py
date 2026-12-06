import json
import os
import socket


def call(tool, arguments=None, **kwargs):
    if isinstance(arguments, str):
        arguments = json.loads(arguments)
    payload = dict(arguments or {})
    payload.update(kwargs)
    sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    sock.connect(os.environ["BSH_TOOL_SOCKET"])
    sock.sendall((json.dumps({"tool": tool, "arguments": payload}) + "\n").encode())
    data = b""
    while not data.endswith(b"\n"):
        chunk = sock.recv(65536)
        if not chunk:
            break
        data += chunk
    sock.close()
    result = json.loads(data)
    if not result.get("ok"):
        raise RuntimeError(result.get("error", "tool failed"))
    return result.get("data")


def schema(tool):
    return call("__schema__", {"name": tool})


def read_file(path, **kwargs):
    return call("read_file", {"path": path, **kwargs})


def read_files(paths, **kwargs):
    return call("read_files", {"paths": paths, **kwargs})


def grep(pattern, path=None, **kwargs):
    # The tool's own signature is grep(pattern, path, ...): accept the path
    # positionally too, so the obvious call binds instead of raising a
    # TypeError the program cannot recover from.
    arguments = {"pattern": pattern, **kwargs}
    if path is not None:
        arguments["path"] = path
    return call("grep", arguments)


def glob(pattern, path=None, **kwargs):
    arguments = {"pattern": pattern, **kwargs}
    if path is not None:
        arguments["path"] = path
    return call("glob", arguments)


def list_dir(path=".", **kwargs):
    return call("list_dir", {"path": path, **kwargs})


def bash(command, **kwargs):
    return call("bash", {"command": command, **kwargs})


def write_file(path, content, **kwargs):
    return call("write_file", {"path": path, "content": content, **kwargs})


def edit_file(path, old_string, new_string, **kwargs):
    return call("edit_file", {"path": path, "old_string": old_string, "new_string": new_string, **kwargs})


def patch(patch_text, **kwargs):
    return call("patch", {"patch": patch_text, **kwargs})


def codel(action, **kwargs):
    return call("codel", {"action": action, **kwargs})


def remember(content, **kwargs):
    return call("remember", {"content": content, **kwargs})


def recall(query, **kwargs):
    return call("recall", {"query": query, **kwargs})


def forget(id, **kwargs):
    return call("forget", {"id": id, **kwargs})
