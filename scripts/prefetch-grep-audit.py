"""Read-only event audit; no server requests, no production writes. python -I SCRIPT DB."""
import sqlite3,json,sys
from pathlib import Path
with sqlite3.connect(Path(sys.argv[1]).resolve().as_uri()+'?mode=ro',uri=True) as c:
 c.execute('PRAGMA query_only=ON')
 for seq,payload in c.execute("SELECT seq,payload_json FROM event WHERE type='tool.state' ORDER BY seq"):
  data=json.loads(payload)
  if data.get('name')=='grep':
   output=data.get('output','')
   print(json.dumps(dict(seq=seq,**data),ensure_ascii=False))
