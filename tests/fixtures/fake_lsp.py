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
    """Like kotlin-lsp's Gradle sync: it takes the init scripts that exist, deletes them as it ends and
    says how it went. FAKE_LSP_LOG gets a line per sync: the picked variant and whether it had a script.
    FAKE_LSP_SYNC_FAILS: "one" fails a sync that has a script, "all" every sync."""
    if "FAKE_LSP_LOG" not in os.environ:
        return
    log = lambda **p: send({"jsonrpc": "2.0", "method": "intellij/importLog", "params": {"type": 3, "message": "", "started": False, **p}})
    log(started=True)
    files = re.search(r'"-D\S+init\.scripts=([^"]+)"', os.environ.get("JAVA_TOOL_OPTIONS", ""))
    files = files.group(1).split(",") if files else []
    taken = [f for f in files if os.path.exists(f)]
    with open(os.environ["FAKE_LSP_LOG"], "a") as f:
        f.write("%s %s\n" % (os.environ.get("LSP_ANDROID_VARIANT"), any("androidComponents" in open(s).read() for s in taken)))
    if "cancel" in text:  # a newer change before Gradle prints: only this message says so
        for s in taken:
            os.remove(s)
        send({"jsonrpc": "2.0", "method": "intellij/workspaceImportState", "params": {"phase": "CANCELLED", "folders": []}})
        for _ in range(200):
            if any(map(os.path.exists, files)):
                break
            time.sleep(0.01)
        return sync()
    log(message="> Configure project :app")
    for _ in range(200):  # a sync takes a while: the editor has time for the next script
        if len(taken) == len(files) or all(map(os.path.exists, files)):
            break
        time.sleep(0.01)
    for f in taken:
        os.remove(f)
    fails = os.environ.get("FAKE_LSP_SYNC_FAILS")
    ok = not (fails == "all" or fails == "one" and taken or "broken(" in text)
    if "sync twice" in text:  # a change that waited for this sync: the next starts with no word in between
        sync()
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
        items = [{"label": "lspSuggestion", "detail": "from fake lsp"}, {"label": "typed:" + typed, "detail": "from fake lsp"}]
        for label in filter(None, os.environ.get("FAKE_LSP_COMPLETION_LABEL", "").split(",")):  # names the editor lists too
            label, _, where = label.partition("|")  # `Name|(x: Int) (com.pkg)`: kotlin-lsp's labelDetails
            items.append({"label": label, "labelDetails": {"detail": where}} if where else {"label": label, "detail": "from fake lsp"})
        if os.environ.get("FAKE_LSP_EMPTY_EDIT"):  # as kotlin-lsp: an empty edit, applied by its own command
            for i in items:
                i["textEdit"] = {"newText": ""}
        send({"jsonrpc": "2.0", "id": mid, "result": {"isIncomplete": False, "items": items}})
    elif method == "textDocument/definition":
        time.sleep(float(os.environ.get("FAKE_LSP_DEF_DELAY", "0")))  # a late answer
        uri = params["textDocument"]["uri"]
        send({"jsonrpc": "2.0", "id": mid, "result": [{"uri": uri, "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}}}]})
    elif method == "textDocument/references":
        time.sleep(float(os.environ.get("FAKE_LSP_REFS_DELAY", "0")))  # a late answer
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
