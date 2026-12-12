#!/usr/bin/env python3
"""A tiny fake Kotlin language server for Droid Lite's end-to-end tests.

It speaks LSP over stdio and answers initialize, completion, definition, references and rename.
It publishes one diagnostic when a document opens, and one per file change it is told about. Every answer is fixed or derived from the
text the editor sent, so the tests can assert exact results."""
import json
import os
import re
import sys
import time

docs = {}


def read():
    length = 0
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            sys.exit(0)
        line = line.decode().strip()
        if not line:
            break
        if line.lower().startswith("content-length:"):
            length = int(line.split(":")[1])
    return json.loads(sys.stdin.buffer.read(length))


def send(msg):
    body = json.dumps(msg).encode()
    sys.stdout.buffer.write(b"Content-Length: %d\r\n\r\n" % len(body) + body)
    sys.stdout.buffer.flush()


def word_at(text, line, col):
    row = text.split("\n")[line]
    for m in re.finditer(r"\w+", row):
        if m.start() <= col <= m.end():
            return m.group(0)
    return ""



def sync(text=""):
    """Like kotlin-lsp's Gradle sync: it deletes the init script it was given and says how it ended.
    FAKE_LSP_LOG gets a line per sync: the picked variant, whether the script was there, its path.
    FAKE_LSP_SYNC_FAILS: "one" fails a sync that has the script, "all" every sync."""
    if "FAKE_LSP_LOG" not in os.environ:
        return
    script = re.search(r"init\.scripts=(\S+)", os.environ.get("JAVA_TOOL_OPTIONS", ""))
    script = script and script.group(1)
    there = bool(script) and os.path.exists(script)
    with open(os.environ["FAKE_LSP_LOG"], "a") as f:
        f.write("%s %s %s\n" % (os.environ.get("LSP_ANDROID_VARIANT"), there, script))
    if there:
        os.remove(script)
    fails = os.environ.get("FAKE_LSP_SYNC_FAILS")
    ok = not (fails == "all" or fails == "one" and there or "broken(" in text)
    send({"jsonrpc": "2.0", "method": "intellij/workspaceImportState", "params": {
        "phase": "FINISHED", "folders": [{"tool": "gradle", "status": "SUCCESS" if ok else "FAILED"}]}})


while True:
    msg = read()
    method, mid, params = msg.get("method"), msg.get("id"), msg.get("params", {})
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": mid, "result": {"capabilities": {}}})
        sync()
    elif method in ("textDocument/didOpen", "textDocument/didChange"):
        # a busy server: the typing measurement sets this to read changes slowly
        time.sleep(float(os.environ.get("FAKE_LSP_DELAY", "0")))
        doc = params["textDocument"]
        docs[doc["uri"]] = doc["text"] if method.endswith("didOpen") else params["contentChanges"][0]["text"]
        if method.endswith("didOpen"):
            send({"jsonrpc": "2.0", "method": "textDocument/publishDiagnostics", "params": {"uri": doc["uri"], "diagnostics": [
                {"range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 7}}, "severity": 1, "message": "fake error from lsp"}]}})
    elif method == "textDocument/completion":
        # a second item names the word at the cursor in the text the server holds, so a test sees what it was sent
        pos, text = params["position"], docs.get(params["textDocument"]["uri"], "")
        typed = word_at(text, pos["line"], pos["character"]) if pos["line"] < text.count("\n") + 1 else ""
        send({"jsonrpc": "2.0", "id": mid, "result": {"isIncomplete": False, "items": [
            {"label": "lspSuggestion", "detail": "from fake lsp"}, {"label": "typed:" + typed, "detail": "from fake lsp"}]}})
    elif method == "textDocument/definition":
        uri = params["textDocument"]["uri"]
        send({"jsonrpc": "2.0", "id": mid, "result": [{"uri": uri, "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}}}]})
    elif method == "textDocument/references":
        uri, pos = params["textDocument"]["uri"], params["position"]
        text = docs.get(uri, "")
        old = word_at(text, pos["line"], pos["character"])
        refs = []
        for i, row in enumerate(text.split("\n")):
            for m in re.finditer(r"\b%s\b" % re.escape(old), row):
                refs.append({"uri": uri, "range": {"start": {"line": i, "character": m.start()}, "end": {"line": i, "character": m.end()}}})
        # like a real server whose index lags: one place in a file that no longer exists
        refs.append({"uri": uri.rsplit("/", 1)[0] + "/Gone.kt", "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}}})
        send({"jsonrpc": "2.0", "id": mid, "result": refs})
    elif method == "workspace/didChangeWatchedFiles":
        for c in params["changes"]:
            if c["uri"].endswith((".gradle", ".gradle.kts")):
                sync(open(c["uri"][len("file://"):]).read())
        for c in params["changes"]:
            send({"jsonrpc": "2.0", "method": "textDocument/publishDiagnostics", "params": {"uri": c["uri"], "diagnostics": [
                {"range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}}, "severity": 3, "message": "watched %d" % c["type"]}]}})
    elif method == "textDocument/rename":
        uri, pos, new = params["textDocument"]["uri"], params["position"], params["newName"]
        text = docs.get(uri, "")
        old = word_at(text, pos["line"], pos["character"])
        edits = []
        for i, row in enumerate(text.split("\n")):
            for m in re.finditer(r"\b%s\b" % re.escape(old), row):
                edits.append({"range": {"start": {"line": i, "character": m.start()}, "end": {"line": i, "character": m.end()}}, "newText": new})
        send({"jsonrpc": "2.0", "id": mid, "result": {"changes": {uri: edits}}})
    elif mid is not None:
        send({"jsonrpc": "2.0", "id": mid, "result": None})
