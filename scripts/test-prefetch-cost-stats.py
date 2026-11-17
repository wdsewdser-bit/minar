import importlib.util, pathlib, sqlite3, unittest, json
spec=importlib.util.spec_from_file_location('stats',pathlib.Path(__file__).with_name('prefetch-cost-stats.py'));s=importlib.util.module_from_spec(spec);spec.loader.exec_module(s)
P={'p/h':dict(input=1,output=5,cache_read=.1,cache_write_5m=1.25,cache_write_1h=2)}
class Costs(unittest.TestCase):
 def test_cache_writes_not_double_counted_and_unknown_not_zero(self):
  r=dict(provider_id='p',model_id='h',source='reported',input_uncached=10,output_total=20,cache_read=30,cache_write_total=100,cache_write_5m=40,cache_write_1h=60)
  self.assertAlmostEqual(s.row_cost(r,P),.000283)
  for patch in (dict(cache_write_5m=None),dict(cache_write_total=101),dict(provider_id='missing'),dict(source='unknown')): self.assertIsNone(s.row_cost(dict(r,**patch),P))
 def test_child_before_main_is_in_same_round_and_mirrors_ignored(self):
  c=sqlite3.connect(':memory:');c.row_factory=sqlite3.Row
  c.executescript('CREATE TABLE event(seq INTEGER,stream_id TEXT,type TEXT,at_ms INTEGER,payload_json TEXT);CREATE TABLE run(id TEXT,session_id TEXT,started_at_ms INTEGER,ended_at_ms INTEGER);CREATE TABLE usage(id TEXT,run_id TEXT,request_key TEXT,purpose TEXT,source TEXT,provider_id TEXT,model_id TEXT,input_uncached INTEGER,output_total INTEGER,cache_read INTEGER,cache_write_total INTEGER,cache_write_5m INTEGER,cache_write_1h INTEGER);')
  for seq,t,at,d in [(1,'input.enqueued',10,{'input_id':'a'}),(2,'subagent.completed',19,{'usage':{'input_tokens':999999}}),(3,'run.finished',30,{}),(4,'input.enqueued',40,{'input_id':'b'}),(5,'run.finished',60,{})]:c.execute('INSERT INTO event VALUES(?,?,?,?,?)',(seq,'s',t,at,json.dumps(d)))
  for id,start,purpose in [('child',11,'prefetch'),('main',20,'main'),('main2',50,'main')]:
   c.execute('INSERT INTO run VALUES(?,?,?,?)',(id,'s',start,start+1));c.execute('INSERT INTO usage VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?)',(id,id,id,purpose,'reported','p','h',10,20,30,100,40,60))
  r=s.summarize(c,P);self.assertEqual([x['group'] for x in r['rounds']],['agent','none']);self.assertAlmostEqual(r['rounds'][0]['cost_usd'],.000566);self.assertEqual(r['rounds'][0]['tokens']['cache_write_total'],200);self.assertEqual(r['unassigned_usage_ids'],[])
 def test_explicit_links_handle_queued_input_intervals(self):
  c=sqlite3.connect(':memory:');c.row_factory=sqlite3.Row
  c.executescript('CREATE TABLE event(seq INTEGER,stream_id TEXT,type TEXT,at_ms INTEGER,payload_json TEXT);CREATE TABLE run(id TEXT,session_id TEXT,started_at_ms INTEGER,ended_at_ms INTEGER);CREATE TABLE usage(id TEXT,run_id TEXT,request_key TEXT,purpose TEXT,source TEXT,provider_id TEXT,model_id TEXT,input_uncached INTEGER,output_total INTEGER,cache_read INTEGER,cache_write_total INTEGER,cache_write_5m INTEGER,cache_write_1h INTEGER);')
  for seq,t,at,d in [(1,'input.enqueued',10,{'input_id':'a'}),(2,'input.enqueued',11,{'input_id':'b'}),(3,'prefetch.timing',25,{'input_id':'a','action':'prefetch'}),(4,'prefetch.turn_link',30,{'input_id':'a','run_id':'ra'}),(4,'prefetch.turn_link',40,{'input_id':'b','run_id':'rb'})]:c.execute('INSERT INTO event VALUES(?,?,?,?,?)',(seq,'s',t,at,json.dumps(d)))
  for id,start in [('ra',20),('rb',35)]:
   c.execute('INSERT INTO run VALUES(?,?,?,?)',(id,'s',start,start+1));c.execute('INSERT INTO usage VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?)',(id,id,id,'main','reported','p','h',10,20,30,100,40,60))
  r=s.summarize(c,P);self.assertEqual([x['usage'][0]['run_id'] for x in r['rounds']],['ra','rb']);self.assertEqual([x['group'] for x in r['rounds']],['local','none']);self.assertEqual(r['unassigned_usage_ids'],[])
if __name__=='__main__':unittest.main()
