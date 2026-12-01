"""Read executable artifact paths from Cargo's JSON build messages."""

import json
import sys


for line in sys.stdin:
    try:
        message = json.loads(line)
    except ValueError:
        sys.stderr.write(line)
        continue
    if message.get("reason") == "compiler-message":
        sys.stderr.write(message["message"].get("rendered") or "")
    elif message.get("reason") == "compiler-artifact" and message.get("executable"):
        target = message["target"]
        if target["kind"] == ["bin"]:
            print(target["name"], message["executable"], sep="\t")
