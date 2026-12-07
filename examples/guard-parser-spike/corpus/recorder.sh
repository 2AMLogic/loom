#!/bin/bash
python3 -c 'import sys,json
d=json.load(sys.stdin)
c=(d.get("tool_input") or {}).get("command")
if c is not None:
    open(sys.argv[1],"a").write(json.dumps(c)+"\n")' "$GUARD_RECORD_FILE" 2>/dev/null
exit 0
