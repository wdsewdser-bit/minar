import sqlite3, pathlib, sys
root=pathlib.Path(sys.argv[1]) if len(sys.argv)>1 else pathlib.Path.home()/'.gemini'/'antigravity-cli'/'conversations'
f=max(root.glob('*.db'),key=lambda p:p.stat().st_mtime)
c=sqlite3.connect(f.as_uri()+'?mode=ro',uri=True)
print('sample',f.name,'bytes',f.stat().st_size)
print('identities',c.execute('select * from trajectory_meta').fetchall())
for col in ['metadata','step_payload']:
 blobs=c.execute('select '+col+' from steps where '+col+' is not null').fetchall()
 print('id occurrences',col,sum(b.count(f.stem.encode()) for b, in blobs),'prefix hex',[b[:8].hex() for b, in blobs[:2]])
for n,s in c.execute("select name,sql from sqlite_master where type='table'").fetchall():
 print('SCHEMA',s)
 print('COUNT',n,c.execute('select count(*) from "'+n+'"').fetchone()[0])
 print('TYPES',c.execute('select '+','.join('typeof("'+r[1]+'")' for r in c.execute('pragma table_info("'+n+'")'))+' from "'+n+'" limit 1').fetchall())
