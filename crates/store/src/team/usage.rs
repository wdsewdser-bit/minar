//! One billing row per actual team attempt; cache probes are a separate category.
use super::*;

#[derive(Serialize)]
struct Detail {
    id: String,
    request_key: String,
    child: String,
    label: Option<String>,
    provider: Option<String>,
    model: Option<String>,
    partial: bool,
    input: Option<u64>,
    cache_read: Option<u64>,
    cache_write: Option<u64>,
    output: Option<u64>,
    cost_usd: Option<f64>,
}

#[derive(Default, Serialize)]
struct Bucket {
    attempts: Vec<Detail>,
    input: Option<u64>,
    cache_read: Option<u64>,
    cache_write: Option<u64>,
    output: Option<u64>,
    cost_usd: Option<f64>,
}

impl Bucket {
    fn add(&mut self, row: Detail) {
        let add = |sum: &mut Option<u64>, v: Option<u64>| {
            if let Some(v) = v {
                *sum = Some(sum.unwrap_or_default().saturating_add(v));
            }
        };
        add(&mut self.input, row.input);
        add(&mut self.cache_read, row.cache_read);
        add(&mut self.cache_write, row.cache_write);
        add(&mut self.output, row.output);
        if let Some(cost) = row.cost_usd {
            self.cost_usd = Some(self.cost_usd.unwrap_or_default() + cost);
        }
        self.attempts.push(row);
    }
}

pub fn usage_by_tier(db: &Connection, team: &str) -> Result<Value, StoreError> {
    // Subagent aggregate rows hold only that card's own model usage (including
    // the lead's own turns). Child results presented to the lead and request
    // events inside private transcripts are not additional billing rows.
    // The first dispatch's key is the child ID; resumes add -run-<sequence>.
    // A probe has its child ID on native_json and is charged on the owner stream.
    let mut q = db.prepare(
        "WITH cards AS (
      SELECT child,owner,label FROM team_cards WHERE team=?1
    ), entries AS (
      SELECT u.id,c.child,c.label,r.tier,u.purpose
      FROM cards c JOIN run r ON r.session_id=c.owner AND r.id>=c.owner||':subagent:' AND r.id<c.owner||':subagent;'
      JOIN usage u ON u.run_id=r.id AND +u.purpose='subagent'
      WHERE u.request_key=c.child OR substr(u.request_key,1,length(c.child)+5)=c.child||'-run-'
      UNION ALL
      SELECT u.id,c.child,c.label,r.tier,u.purpose
      FROM cards c JOIN run r ON r.session_id=c.owner AND r.id>=c.owner||':keepalive:' AND r.id<c.owner||':keepalive;'
      JOIN usage u ON u.run_id=r.id AND +u.purpose='cache_keepalive'
      WHERE json_extract(u.native_json,'$.child_session_id')=c.child
    )
    SELECT u.id,u.request_key,e.child,e.label,u.provider_id,u.model_id,
      COALESCE(json_extract(u.native_json,'$.partial'),0),u.input_uncached,u.cache_read,
      u.cache_write_total,u.output_total,json_extract(u.cost_policy_json,'$.cost_usd'),e.tier,e.purpose
    FROM entries e JOIN usage u ON u.id=e.id ORDER BY u.finalized_at_ms,u.id",
    )?;
    let rows = q.query_map([team], |r| {
        Ok((
            r.get::<_, String>(12)?,
            r.get::<_, String>(13)?,
            Detail {
                id: r.get(0)?,
                request_key: r.get(1)?,
                child: r.get(2)?,
                label: r.get(3)?,
                provider: r.get(4)?,
                model: r.get(5)?,
                partial: r.get(6)?,
                input: r.get(7)?,
                cache_read: r.get(8)?,
                cache_write: r.get(9)?,
                output: r.get(10)?,
                cost_usd: r.get(11)?,
            },
        ))
    })?;
    let mut tiers: BTreeMap<String, Bucket> = BTreeMap::new();
    let mut keeper = Bucket::default();
    for row in rows {
        let (tier, purpose, detail) = row?;
        if purpose == "cache_keepalive" {
            keeper.add(detail);
        } else {
            tiers.entry(tier).or_default().add(detail);
        }
    }
    Ok(json!({"tiers":tiers,"keeper":keeper}))
}
