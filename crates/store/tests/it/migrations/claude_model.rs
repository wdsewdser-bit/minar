use harness_store::{apply_migrations, apply_migrations_with, MIGRATIONS};
use rusqlite::Connection;
#[test]
fn e_existing_session_and_tier_aliases_migrate_but_custom_values_survive() {
    let mut c = Connection::open_in_memory().unwrap();
    apply_migrations_with(&mut c, &MIGRATIONS[..3]).unwrap();
    c.execute("INSERT INTO workspace VALUES ('w','w','w',0)", []).unwrap();
    for (id, model, explicit) in
        [("alias", "haiku", "claude-bridge/haiku"), ("custom", "custom-model-v1", "claude-bridge/custom-model-v1")]
    {
        c.execute("INSERT INTO stream VALUES (?1,'session',0)", [id]).unwrap();
        c.execute("INSERT INTO session(id,workspace_id,title,backend_id,model_id,features_json,policy_json,settings_json,state,created_at_ms,updated_at_ms) VALUES (?1,'w','test','claude-bridge',?2,'{}','{}',?3,'idle',0,0)",(id,model,serde_json::json!({"explicit_model":explicit,"keep":"custom-setting"}).to_string())).unwrap();
    }
    c.execute("INSERT INTO tier_binding(scope,owner_id,tier,primary_provider_id,primary_model_id,default_thinking,updated_at_ms) VALUES ('machine','default','high','claude-bridge','opus','high',0)",[]).unwrap();
    apply_migrations(&mut c).unwrap();
    apply_migrations(&mut c).unwrap();
    let row: (String,String,String)=c.query_row("SELECT model_id,json_extract(settings_json,'$.explicit_model'),json_extract(settings_json,'$.keep') FROM session WHERE id='alias'",[],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).unwrap();
    assert_eq!(row, ("claude-haiku-5-5".into(), "claude-bridge/claude-haiku-5-5".into(), "custom-setting".into()));
    assert_eq!(
        c.query_row("SELECT model_id FROM session WHERE id='custom'", [], |r| r.get::<_, String>(0)).unwrap(),
        "custom-model-v1"
    );
    assert_eq!(
        c.query_row("SELECT primary_model_id FROM tier_binding", [], |r| r.get::<_, String>(0)).unwrap(),
        "claude-opus-5-5"
    );
}
