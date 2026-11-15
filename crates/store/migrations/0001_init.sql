PRAGMA foreign_keys = ON;

CREATE TABLE schema_migration (
  version INTEGER PRIMARY KEY,
  checksum TEXT NOT NULL,
  applied_at_ms INTEGER NOT NULL
);

CREATE TABLE meta (
  key TEXT PRIMARY KEY,
  value_json TEXT NOT NULL CHECK(json_valid(value_json))
);

CREATE TABLE workspace (
  id TEXT PRIMARY KEY,
  path_display TEXT NOT NULL,
  path_key TEXT NOT NULL UNIQUE,
  created_at_ms INTEGER NOT NULL
);

CREATE TABLE stream (
  id TEXT PRIMARY KEY,
  kind TEXT NOT NULL CHECK(kind IN ('global','session')),
  last_seq INTEGER NOT NULL DEFAULT 0 CHECK(last_seq >= 0)
);
INSERT INTO stream(id,kind) VALUES ('global','global');

-- 四档位抽象模型绑定表（支持全局与项目级覆盖，由用户在设置页自由配置）
CREATE TABLE tier_binding (
  scope TEXT NOT NULL CHECK(scope IN ('machine','project')),
  owner_id TEXT NOT NULL,
  tier TEXT NOT NULL CHECK(tier IN ('low','med','high','xhigh')),
  primary_provider_id TEXT NOT NULL,
  primary_model_id TEXT NOT NULL,
  default_thinking TEXT NOT NULL CHECK(default_thinking IN ('off','low','medium','high','xhigh')),
  fallback_provider_id TEXT,
  fallback_model_id TEXT,
  fallback_thinking TEXT CHECK(fallback_thinking IS NULL OR fallback_thinking IN ('off','low','medium','high','xhigh')),
  updated_at_ms INTEGER NOT NULL,
  PRIMARY KEY(scope, owner_id, tier)
);

-- 独立配额桶水位表（区分 agy:hydrogen, agy:flagship, claude:weekly, deepseek:free_daily 等独立池）
CREATE TABLE quota_bucket (
  bucket_id TEXT PRIMARY KEY,
  provider_id TEXT NOT NULL,
  label TEXT NOT NULL,
  used_percent REAL CHECK(used_percent IS NULL OR (used_percent >= 0.0 AND used_percent <= 100.0)),
  reset_at_ms INTEGER,
  watermark_state TEXT NOT NULL DEFAULT 'normal' CHECK(watermark_state IN ('normal','tight','critical','exhausted','unknown')),
  raw_json TEXT NOT NULL CHECK(json_valid(raw_json)),
  observed_at_ms INTEGER NOT NULL
);

CREATE TABLE session (
  id TEXT PRIMARY KEY REFERENCES stream(id),
  workspace_id TEXT NOT NULL REFERENCES workspace(id),
  parent_session_id TEXT REFERENCES session(id) ON DELETE RESTRICT,
  active_checkpoint_id TEXT REFERENCES checkpoint(id) ON DELETE RESTRICT,
  tx_start_checkpoint_id TEXT REFERENCES checkpoint(id) ON DELETE RESTRICT,
  title TEXT NOT NULL,
  baseline_tier TEXT NOT NULL DEFAULT 'med' CHECK(baseline_tier IN ('low','med','high','xhigh')),
  active_tier TEXT NOT NULL DEFAULT 'med' CHECK(active_tier IN ('low','med','high','xhigh')),
  backend_id TEXT NOT NULL,
  model_id TEXT NOT NULL,
  current_thinking TEXT NOT NULL DEFAULT 'medium' CHECK(current_thinking IN ('off','low','medium','high','xhigh')),
  override_duration TEXT NOT NULL DEFAULT 'pinned' CHECK(override_duration IN ('once','turn','pinned')),
  consecutive_low_failures INTEGER NOT NULL DEFAULT 0,
  epoch_no INTEGER NOT NULL DEFAULT 1,
  features_json TEXT NOT NULL CHECK(json_valid(features_json)),
  policy_json TEXT NOT NULL CHECK(json_valid(policy_json)),
  settings_json TEXT NOT NULL CHECK(json_valid(settings_json)),
  state TEXT NOT NULL CHECK(state IN ('idle','running','paused','archived','deleted')),
  created_at_ms INTEGER NOT NULL,
  updated_at_ms INTEGER NOT NULL
);
CREATE INDEX session_workspace_updated ON session(workspace_id,updated_at_ms DESC,id);

CREATE TABLE event (
  gseq INTEGER PRIMARY KEY AUTOINCREMENT,
  event_id TEXT NOT NULL UNIQUE,
  stream_id TEXT NOT NULL REFERENCES stream(id) ON DELETE RESTRICT,
  seq INTEGER NOT NULL CHECK(seq > 0),
  type TEXT NOT NULL,
  event_version INTEGER NOT NULL CHECK(event_version > 0),
  at_ms INTEGER NOT NULL,
  operation_id TEXT,
  run_id TEXT,
  payload_json TEXT NOT NULL CHECK(json_valid(payload_json)),
  UNIQUE(stream_id,seq)
);
CREATE INDEX event_stream_gseq ON event(stream_id,gseq);
CREATE INDEX event_operation ON event(operation_id) WHERE operation_id IS NOT NULL;
CREATE INDEX event_run ON event(run_id,gseq) WHERE run_id IS NOT NULL;

-- 全局统一 BLAKE3 内容寻址存储表（hash 列为 64 位十六进制 BLAKE3，前 8 位即 rev_short）
CREATE TABLE blob (
  hash TEXT PRIMARY KEY,
  rev_short TEXT NOT NULL,
  byte_len INTEGER NOT NULL CHECK(byte_len >= 0),
  media_type TEXT NOT NULL,
  storage TEXT NOT NULL CHECK(storage IN ('inline','file','evicted')),
  inline_data BLOB,
  relpath TEXT UNIQUE,
  created_at_ms INTEGER NOT NULL,
  CHECK((storage='inline' AND inline_data IS NOT NULL AND relpath IS NULL)
     OR (storage='file' AND inline_data IS NULL AND relpath IS NOT NULL)
     OR (storage='evicted' AND inline_data IS NULL AND relpath IS NULL))
);
CREATE INDEX blob_rev_short ON blob(rev_short);

CREATE TABLE event_blob (
  event_id TEXT NOT NULL REFERENCES event(event_id) ON DELETE RESTRICT,
  blob_hash TEXT NOT NULL REFERENCES blob(hash) ON DELETE RESTRICT,
  purpose TEXT NOT NULL,
  PRIMARY KEY(event_id,blob_hash,purpose)
);
CREATE INDEX event_blob_hash ON event_blob(blob_hash);

CREATE TABLE artifact (
  id TEXT NOT NULL,
  version INTEGER NOT NULL CHECK(version > 0),
  session_id TEXT REFERENCES session(id) ON DELETE RESTRICT,
  kind TEXT NOT NULL,
  body_hash TEXT NOT NULL REFERENCES blob(hash) ON DELETE RESTRICT,
  source_event_id TEXT NOT NULL REFERENCES event(event_id),
  created_at_ms INTEGER NOT NULL,
  PRIMARY KEY(id,version)
);
CREATE INDEX artifact_session_kind ON artifact(session_id,kind,version DESC);

CREATE TABLE message (
  id TEXT PRIMARY KEY,
  session_id TEXT NOT NULL REFERENCES session(id) ON DELETE RESTRICT,
  run_id TEXT,
  role TEXT NOT NULL CHECK(role IN ('user','assistant','tool','system_squash')),
  finalized_seq INTEGER NOT NULL,
  body_hash TEXT NOT NULL REFERENCES blob(hash) ON DELETE RESTRICT,
  canonical_bytes_hash TEXT REFERENCES blob(hash) ON DELETE RESTRICT,
  skeletal_summary TEXT NOT NULL,
  raw_thinking_tokens INTEGER NOT NULL DEFAULT 0,
  is_thinking_pruned INTEGER NOT NULL DEFAULT 0 CHECK(is_thinking_pruned IN (0,1)),
  is_squashed INTEGER NOT NULL DEFAULT 0 CHECK(is_squashed IN (0,1)),
  is_pinned INTEGER NOT NULL DEFAULT 0 CHECK(is_pinned IN (0,1)),
  image_ttl_remaining INTEGER,
  complete INTEGER NOT NULL CHECK(complete IN (0,1)),
  source_event_id TEXT NOT NULL UNIQUE REFERENCES event(event_id),
  FOREIGN KEY(session_id,finalized_seq) REFERENCES event(stream_id,seq)
);
CREATE INDEX message_session_seq ON message(session_id,finalized_seq,id);

CREATE TABLE checkpoint (
  id TEXT PRIMARY KEY,
  session_id TEXT NOT NULL REFERENCES session(id) ON DELETE RESTRICT,
  through_seq INTEGER NOT NULL,
  through_gseq INTEGER NOT NULL REFERENCES event(gseq),
  epoch_no INTEGER NOT NULL,
  basis_checkpoint_id TEXT REFERENCES checkpoint(id) ON DELETE RESTRICT,
  context_spec_hash TEXT NOT NULL REFERENCES blob(hash) ON DELETE RESTRICT,
  context_hash TEXT NOT NULL,
  file_change_cut INTEGER NOT NULL,
  is_tx_start INTEGER NOT NULL DEFAULT 0 CHECK(is_tx_start IN (0,1)),
  has_applied_writes INTEGER NOT NULL DEFAULT 0 CHECK(has_applied_writes IN (0,1)),
  created_at_ms INTEGER NOT NULL,
  FOREIGN KEY(session_id,through_seq) REFERENCES event(stream_id,seq)
);
CREATE INDEX checkpoint_session_cut ON checkpoint(session_id,through_seq);

CREATE TABLE checkpoint_message (
  checkpoint_id TEXT NOT NULL REFERENCES checkpoint(id) ON DELETE RESTRICT,
  ordinal INTEGER NOT NULL,
  message_id TEXT NOT NULL REFERENCES message(id) ON DELETE RESTRICT,
  PRIMARY KEY(checkpoint_id,ordinal),
  UNIQUE(checkpoint_id,message_id)
);

CREATE TABLE checkpoint_blob (
  checkpoint_id TEXT NOT NULL REFERENCES checkpoint(id) ON DELETE RESTRICT,
  blob_hash TEXT NOT NULL REFERENCES blob(hash) ON DELETE RESTRICT,
  PRIMARY KEY(checkpoint_id,blob_hash)
);

CREATE TABLE backend_checkpoint (
  checkpoint_id TEXT NOT NULL REFERENCES checkpoint(id) ON DELETE RESTRICT,
  backend_id TEXT NOT NULL,
  scope_hash TEXT NOT NULL,
  native_session_id TEXT NOT NULL,
  native_boundary_id TEXT NOT NULL,
  binding_hash TEXT NOT NULL REFERENCES blob(hash) ON DELETE RESTRICT,
  executable_version TEXT NOT NULL,
  adapter_version TEXT NOT NULL,
  PRIMARY KEY(checkpoint_id,backend_id)
);

-- Layer 3 第一级：正文 <note> 流式账本、用户 Pin 钉住项与永驻决策表
CREATE TABLE ledger_note (
  id TEXT PRIMARY KEY,
  session_id TEXT NOT NULL REFERENCES session(id) ON DELETE RESTRICT,
  kind TEXT NOT NULL CHECK(kind IN ('decision','progress','constraint','reasoning','pinned_slice')),
  task_key TEXT,
  status TEXT CHECK(status IS NULL OR status IN ('todo','active','done','blocked','revoked','unverified_evidence')),
  content TEXT NOT NULL,
  evidence_seq INTEGER,
  is_pinned INTEGER NOT NULL DEFAULT 0 CHECK(is_pinned IN (0,1)),
  source_event_id TEXT NOT NULL REFERENCES event(event_id),
  created_at_ms INTEGER NOT NULL,
  updated_at_ms INTEGER NOT NULL
);
CREATE INDEX ledger_note_session_active ON ledger_note(session_id,is_pinned DESC,kind,status);

-- Layer 3 第二级：远古历史章节卡表（滑动折叠目录，单卡 ~350 Tokens）
CREATE TABLE chapter_card (
  id TEXT PRIMARY KEY,
  session_id TEXT NOT NULL REFERENCES session(id) ON DELETE RESTRICT,
  start_seq INTEGER NOT NULL,
  end_seq INTEGER NOT NULL,
  title TEXT NOT NULL,
  user_quotes_json TEXT NOT NULL CHECK(json_valid(user_quotes_json)),
  outcome_summary TEXT NOT NULL,
  token_count INTEGER NOT NULL CHECK(token_count >= 0),
  source_event_id TEXT NOT NULL REFERENCES event(event_id),
  created_at_ms INTEGER NOT NULL,
  UNIQUE(session_id,start_seq,end_seq)
);
CREATE INDEX chapter_card_session_seq ON chapter_card(session_id,start_seq);

-- 热文件工作集表（支撑前置小模型预取、expected_rev 校验与用户 Pin 钉住）
CREATE TABLE file_workset (
  workspace_id TEXT NOT NULL REFERENCES workspace(id) ON DELETE RESTRICT,
  session_id TEXT NOT NULL REFERENCES session(id) ON DELETE RESTRICT,
  path_key TEXT NOT NULL,
  path_display TEXT NOT NULL,
  current_blob_hash TEXT NOT NULL,
  rev_short TEXT NOT NULL,
  last_touched_seq INTEGER NOT NULL,
  is_hot INTEGER NOT NULL DEFAULT 1 CHECK(is_hot IN (0,1)),
  is_pinned INTEGER NOT NULL DEFAULT 0 CHECK(is_pinned IN (0,1)),
  updated_at_ms INTEGER NOT NULL,
  PRIMARY KEY(session_id,path_key)
);
CREATE INDEX file_workset_hot ON file_workset(session_id,is_pinned DESC,is_hot,last_touched_seq DESC);

CREATE TABLE run (
  id TEXT PRIMARY KEY,
  session_id TEXT NOT NULL REFERENCES session(id) ON DELETE RESTRICT,
  epoch_no INTEGER NOT NULL,
  tier TEXT NOT NULL CHECK(tier IN ('low','med','high','xhigh')),
  backend_id TEXT NOT NULL,
  model_id TEXT NOT NULL,
  thinking_level TEXT NOT NULL CHECK(thinking_level IN ('off','low','medium','high','xhigh')),
  state TEXT NOT NULL CHECK(state IN ('starting','running','gated','stopping','succeeded','failed','cancelled','uncertain')),
  budget_json TEXT NOT NULL CHECK(json_valid(budget_json)),
  authorization_json TEXT NOT NULL CHECK(json_valid(authorization_json)),
  started_at_ms INTEGER NOT NULL,
  ended_at_ms INTEGER
);
CREATE UNIQUE INDEX run_one_active_per_session ON run(session_id)
  WHERE state IN ('starting','running','gated','stopping');

CREATE TABLE inbox (
  id TEXT PRIMARY KEY,
  session_id TEXT NOT NULL REFERENCES session(id) ON DELETE RESTRICT,
  enqueued_seq INTEGER NOT NULL,
  content_hash TEXT NOT NULL REFERENCES blob(hash),
  prefetched_slices_json TEXT CHECK(prefetched_slices_json IS NULL OR json_valid(prefetched_slices_json)),
  device_id TEXT NOT NULL REFERENCES device(id),
  requested_delivery TEXT NOT NULL CHECK(requested_delivery IN ('queue','steer')),
  effective_delivery TEXT CHECK(effective_delivery IN ('next_step','next_turn')),
  state TEXT NOT NULL CHECK(state IN ('pending','delivered','cancelled')),
  delivered_run_id TEXT REFERENCES run(id),
  created_at_ms INTEGER NOT NULL,
  FOREIGN KEY(session_id,enqueued_seq) REFERENCES event(stream_id,seq)
);
CREATE INDEX inbox_pending ON inbox(session_id,enqueued_seq) WHERE state='pending';

CREATE TABLE tool_call (
  id TEXT PRIMARY KEY,
  run_id TEXT NOT NULL REFERENCES run(id),
  native_call_id TEXT,
  name TEXT NOT NULL,
  version TEXT NOT NULL,
  rationale TEXT,
  squash_requested INTEGER NOT NULL DEFAULT 0 CHECK(squash_requested IN (0,1)),
  state TEXT NOT NULL CHECK(state IN ('proposed','awaiting_permission','running','completed','failed','cancelled','uncertain')),
  effect_class TEXT NOT NULL CHECK(effect_class IN ('read','mutate','exec')),
  args_hash TEXT NOT NULL REFERENCES blob(hash),
  result_hash TEXT REFERENCES blob(hash),
  started_at_ms INTEGER,
  ended_at_ms INTEGER,
  UNIQUE(run_id,native_call_id)
);
CREATE INDEX tool_call_run_state ON tool_call(run_id,state);

CREATE TABLE job (
  id TEXT PRIMARY KEY,
  session_id TEXT REFERENCES session(id),
  parent_run_id TEXT REFERENCES run(id),
  call_id TEXT REFERENCES tool_call(id),
  kind TEXT NOT NULL CHECK(kind IN ('exec','daemon','subagent','run_code','prefetch','compact','restore','auth')),
  preset TEXT,
  tier TEXT CHECK(tier IS NULL OR tier IN ('low','med','high','xhigh')),
  model_id TEXT,
  state TEXT NOT NULL CHECK(state IN ('queued','running','succeeded','failed','cancelled','uncertain')),
  spec_json TEXT NOT NULL CHECK(json_valid(spec_json)),
  result_json TEXT CHECK(result_json IS NULL OR json_valid(result_json)),
  owner_instance_id TEXT,
  process_identity_json TEXT CHECK(process_identity_json IS NULL OR json_valid(process_identity_json)),
  created_at_ms INTEGER NOT NULL,
  updated_at_ms INTEGER NOT NULL
);
CREATE INDEX job_session_state ON job(session_id,state,created_at_ms);

CREATE TABLE permission (
  id TEXT PRIMARY KEY,
  session_id TEXT NOT NULL REFERENCES session(id),
  call_id TEXT NOT NULL REFERENCES tool_call(id),
  request_json TEXT NOT NULL CHECK(json_valid(request_json)),
  state TEXT NOT NULL CHECK(state IN ('pending','resolved','expired','cancelled')),
  decision_json TEXT CHECK(decision_json IS NULL OR json_valid(decision_json)),
  resolved_by_device_id TEXT REFERENCES device(id),
  expires_at_ms INTEGER NOT NULL
);
CREATE INDEX permission_pending ON permission(session_id,expires_at_ms) WHERE state='pending';

CREATE TABLE file_change (
  id TEXT PRIMARY KEY,
  workspace_id TEXT NOT NULL REFERENCES workspace(id),
  call_id TEXT REFERENCES tool_call(id),
  source_checkpoint_id TEXT REFERENCES checkpoint(id),
  path_display TEXT NOT NULL,
  path_key TEXT NOT NULL,
  operation TEXT NOT NULL CHECK(operation IN ('create','replace','delete')),
  before_exists INTEGER NOT NULL CHECK(before_exists IN (0,1)),
  before_blob_hash TEXT REFERENCES blob(hash) ON DELETE RESTRICT,
  before_blake3 TEXT,
  after_exists INTEGER NOT NULL CHECK(after_exists IN (0,1)),
  after_blob_hash TEXT REFERENCES blob(hash) ON DELETE RESTRICT,
  after_blake3 TEXT,
  unified_diff TEXT NOT NULL DEFAULT '',
  preflight_status TEXT NOT NULL DEFAULT 'not_run' CHECK(preflight_status IN ('passed','failed','skipped','not_run')),
  metadata_json TEXT NOT NULL CHECK(json_valid(metadata_json)),
  phase TEXT NOT NULL CHECK(phase IN ('prepared','applied','uncertain','restored')),
  prepared_gseq INTEGER NOT NULL REFERENCES event(gseq),
  completed_gseq INTEGER REFERENCES event(gseq),
  CHECK((before_exists=0 AND before_blob_hash IS NULL AND before_blake3 IS NULL)
     OR (before_exists=1 AND before_blob_hash IS NOT NULL AND before_blake3 IS NOT NULL)),
  CHECK((after_exists=0 AND after_blob_hash IS NULL AND after_blake3 IS NULL)
     OR (after_exists=1 AND after_blob_hash IS NOT NULL AND after_blake3 IS NOT NULL)),
  CHECK((phase IN ('prepared','uncertain') AND completed_gseq IS NULL)
     OR (phase IN ('applied','restored') AND completed_gseq IS NOT NULL)),
  CHECK((phase IN ('prepared','uncertain') AND after_exists=0
         AND ((operation='create' AND before_exists=0)
           OR (operation IN ('replace','delete') AND before_exists=1)))
     OR (phase='applied'
         AND ((operation='create' AND before_exists=0 AND after_exists=1)
           OR (operation='replace' AND before_exists=1 AND after_exists=1)
           OR (operation='delete' AND before_exists=1 AND after_exists=0)))
     OR (phase='restored'
         AND ((operation='create' AND before_exists=0 AND after_exists=1)
           OR (operation='replace' AND after_exists=1)
           OR (operation='delete' AND before_exists=1 AND after_exists=0))))
);
CREATE INDEX file_change_workspace_path ON file_change(workspace_id,path_key,prepared_gseq);

CREATE TABLE device (
  id TEXT PRIMARY KEY,
  label TEXT NOT NULL,
  client_kind TEXT NOT NULL,
  token_hash TEXT NOT NULL UNIQUE,
  scopes_json TEXT NOT NULL CHECK(json_valid(scopes_json)),
  auth_revision INTEGER NOT NULL DEFAULT 1,
  created_at_ms INTEGER NOT NULL,
  last_seen_at_ms INTEGER,
  expires_at_ms INTEGER,
  revoked_at_ms INTEGER
);

CREATE TABLE pair_code (
  code_hash TEXT PRIMARY KEY,
  created_by_device_id TEXT NOT NULL REFERENCES device(id),
  scopes_json TEXT NOT NULL CHECK(json_valid(scopes_json)),
  expires_at_ms INTEGER NOT NULL,
  consumed_at_ms INTEGER,
  consumed_by_device_id TEXT REFERENCES device(id)
);

CREATE TABLE command_dedupe (
  device_id TEXT NOT NULL REFERENCES device(id),
  command_id TEXT NOT NULL,
  method TEXT NOT NULL,
  params_hash TEXT NOT NULL,
  accepted_result_json TEXT NOT NULL CHECK(json_valid(accepted_result_json)),
  accepted_gseq INTEGER NOT NULL,
  created_at_ms INTEGER NOT NULL,
  PRIMARY KEY(device_id,command_id)
);
CREATE INDEX command_dedupe_gc ON command_dedupe(created_at_ms);

CREATE TABLE usage (
  id TEXT PRIMARY KEY,
  run_id TEXT NOT NULL REFERENCES run(id),
  request_key TEXT NOT NULL,
  quota_bucket_id TEXT NOT NULL,
  source TEXT NOT NULL CHECK(source IN ('reported','estimated','unknown')),
  input_uncached INTEGER,
  cache_write_5m INTEGER,
  cache_write_1h INTEGER,
  cache_read INTEGER,
  output_total INTEGER,
  reasoning_output_subset INTEGER,
  tokens_saved_by_squash INTEGER DEFAULT 0,
  native_json TEXT NOT NULL CHECK(json_valid(native_json)),
  cost_policy_json TEXT NOT NULL CHECK(json_valid(cost_policy_json)),
  finalized_at_ms INTEGER NOT NULL,
  UNIQUE(run_id,request_key)
);

CREATE TABLE config_entry (
  scope TEXT NOT NULL,
  owner_id TEXT NOT NULL,
  revision INTEGER NOT NULL,
  body_json TEXT NOT NULL CHECK(json_valid(body_json)),
  source_event_id TEXT REFERENCES event(event_id),
  PRIMARY KEY(scope,owner_id)
);

CREATE TABLE projection_checkpoint (
  stream_id TEXT PRIMARY KEY REFERENCES stream(id),
  through_seq INTEGER NOT NULL,
  reducer_version INTEGER NOT NULL,
  state_hash TEXT NOT NULL REFERENCES blob(hash)
);

CREATE VIRTUAL TABLE message_search USING fts5(
  message_id UNINDEXED,
  session_id UNINDEXED,
  seq UNINDEXED,
  skeletal_text,
  rationale_text,
  tokenize='unicode61'
);

CREATE TRIGGER message_search_ai AFTER INSERT ON message BEGIN
  DELETE FROM message_search WHERE message_id = NEW.id;
  INSERT INTO message_search (message_id, session_id, seq, skeletal_text, rationale_text)
  VALUES (NEW.id, NEW.session_id, NEW.finalized_seq, NEW.skeletal_summary, '');
END;

CREATE TRIGGER message_search_au AFTER UPDATE OF skeletal_summary, is_thinking_pruned, is_squashed ON message BEGIN
  UPDATE message_search
  SET skeletal_text = NEW.skeletal_summary,
      rationale_text = CASE WHEN NEW.is_thinking_pruned = 1 THEN '' ELSE rationale_text END
  WHERE message_id = NEW.id;
END;

CREATE TRIGGER message_search_ad AFTER DELETE ON message BEGIN
  DELETE FROM message_search WHERE message_id = OLD.id;
END;
