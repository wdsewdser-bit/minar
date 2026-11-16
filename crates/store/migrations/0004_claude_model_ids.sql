-- Only known aliases change; custom complete IDs and provider settings remain intact.
UPDATE tier_binding SET primary_model_id=CASE primary_model_id WHEN 'haiku' THEN 'claude-haiku-5-5' WHEN 'opus' THEN 'claude-opus-5-5' WHEN 'sonnet' THEN 'claude-sonnet-5-5' WHEN 'fable' THEN 'claude-fable-5-2' ELSE primary_model_id END WHERE primary_provider_id='claude-bridge';
UPDATE tier_binding SET fallback_model_id=CASE fallback_model_id WHEN 'haiku' THEN 'claude-haiku-5-5' WHEN 'opus' THEN 'claude-opus-5-5' WHEN 'sonnet' THEN 'claude-sonnet-5-5' WHEN 'fable' THEN 'claude-fable-5-2' ELSE fallback_model_id END WHERE fallback_provider_id='claude-bridge';
UPDATE session SET model_id=CASE model_id WHEN 'haiku' THEN 'claude-haiku-5-5' WHEN 'opus' THEN 'claude-opus-5-5' WHEN 'sonnet' THEN 'claude-sonnet-5-5' WHEN 'fable' THEN 'claude-fable-5-2' ELSE model_id END WHERE backend_id='claude-bridge';
UPDATE session SET settings_json=json_set(settings_json,'$.explicit_model',
 CASE json_extract(settings_json,'$.explicit_model')
 WHEN 'claude-bridge/haiku' THEN 'claude-bridge/claude-haiku-5-5'
 WHEN 'claude-bridge/opus' THEN 'claude-bridge/claude-opus-5-5'
 WHEN 'claude-bridge/sonnet' THEN 'claude-bridge/claude-sonnet-5-5'
 WHEN 'claude-bridge/fable' THEN 'claude-bridge/claude-fable-5-2'
 ELSE json_extract(settings_json,'$.explicit_model') END)
WHERE json_extract(settings_json,'$.explicit_model') IN ('claude-bridge/haiku','claude-bridge/opus','claude-bridge/sonnet','claude-bridge/fable');

