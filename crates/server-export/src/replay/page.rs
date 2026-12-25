//! What a subscriber gets next.

use super::*;

impl Dispatcher {
    pub(super) fn page(&self, sub: &mut Subscription, pending: &mut Pending, row_limit: usize) -> Result<Vec<Value>> {
        if pending.events_done {
            return Ok(Vec::new());
        }
        let mut streams: Vec<_> = sub.sessions.iter().cloned().collect();
        if sub.global {
            streams.push("global".into());
        }
        if streams.is_empty() {
            pending.events_done = true;
            pending.after = pending.cut;
            return Ok(Vec::new());
        }
        let streams = serde_json::to_string(&streams)?;
        let after = pending.after;
        let h = pending.cut;
        let manage = sub.manage;
        let exact_page = pending.exact_page;
        let window_gseq = pending.window.map_or(0, |(_, gseq)| gseq);
        let timeline_v1 = sub.timeline_v1;
        // Control events before the window already traveled in the first screen.
        let older_history = timeline_v1 && exact_page;
        let compact = sub.baseline_parts.is_some();
        let child_view = sub.child_view;
        let excluded = if child_view { serde_json::to_string(&CHILD_VIEW_EXCLUDED_TYPES)? } else { "[]".to_owned() };
        // Only baselines aggregate. Original incremental envelopes cannot
        // partially overlap a client's cached aggregate at either edge.
        let merge = pending.mode == Mode::Baseline;
        let scan = if merge { (row_limit * PART_SCAN_FACTOR).min(MAX_SCAN_ROWS).max(row_limit) } else { row_limit };
        let (events,last,done,read,decoded,requested,floor)=self.store.read_with(move |c| {
            let snapshot=c.unchecked_transaction()?;
            let floor=part_packing::floor(&snapshot,h+1)?;
            // 先用 stream 索引限制行和切点，再构造有大小上限的 JSON；SQL LIMIT 也限制排序缓冲 / Index-filter rows/cut before size-limited JSON construction; LIMIT also bounds the sorter.
            let mut q=snapshot.prepare("WITH selected AS MATERIALIZED (
                SELECT gseq FROM event INDEXED BY event_stream_gseq
                WHERE stream_id IN (SELECT value FROM json_each(?1)) AND gseq>?2 AND gseq<=COALESCE((SELECT gseq FROM
                    (SELECT gseq,part_boundaries IS NOT NULL AS packed FROM event WHERE gseq>?3 ORDER BY gseq LIMIT 1)
                     WHERE packed),?3) AND (?4 OR type<>'device.changed') AND type NOT IN (SELECT value FROM json_each(?12))
                     AND CASE WHEN stream_id='global' THEN 1 WHEN type IN (
                         'session.created','session.changed','tier.decision','effort.changed','context.usage',
                         'permission.requested','permission.resolved','context.bridge_handoff_mode',
                         'note.recorded','pin.changed','context.activated','checkpoint.sealed') THEN NOT ?10
                         ELSE gseq>=?7 END
                 ORDER BY gseq LIMIT ?5), projected AS (
                 SELECT e.event_id,e.stream_id,e.seq,e.gseq,e.type,e.event_version,e.at_ms,
                     e.operation_id,e.run_id,e.part_boundaries, CASE
                     WHEN e.type='message.finalized' AND json_type(e.payload_json,'$.content_ref')='object'
                     THEN json_remove(e.payload_json,'$.text')
                     WHEN ?8 AND e.type='context.bridge_action' THEN '{}'
                     WHEN ?11 AND e.type='file.change' AND json_type(e.payload_json,'$.lines_added') IS NOT NULL
                     THEN json_remove(e.payload_json,'$.workspace_id','$.call_id')
                     WHEN ?11 AND e.type IN ('decision.completed','file.change') THEN '{}'
                     WHEN ?11 AND e.type='usage.recorded' THEN CASE WHEN json_type(e.payload_json,'$.cache_ttl_remaining_ms') IN ('integer','real')
                         THEN json_object('cache_ttl_remaining_ms',json_extract(e.payload_json,'$.cache_ttl_remaining_ms')) ELSE '{}' END
                     WHEN ?11 AND e.type='job.changed' THEN CASE WHEN json_type(e.payload_json,'$.background')='true'
                         THEN (SELECT json_group_object(key,json(e.payload_json -> key)) FROM json_each(e.payload_json)
                             WHERE key IN ('job_id','background','kind','state','command_summary','output_summary','call_id','origin_run_id')) ELSE '{}' END
                     WHEN ?13 AND e.type='tool.state' AND COALESCE(json_extract(e.payload_json,'$.name'),'') NOT IN ('report','prefetch')
                         AND (json_type(e.payload_json,'$.output') IS NOT NULL OR json_type(e.payload_json,'$.display') IS NOT NULL
                             OR json_type(e.payload_json,'$.error') IS NOT NULL)
                     THEN json_set(json_remove(e.payload_json,'$.output','$.display','$.error'),'$.replay_content_deferred',json('true'))
                     WHEN (?8 OR ?11) AND e.type='tool.state' AND COALESCE(json_extract(e.payload_json,'$.name'),'') NOT IN ('report','prefetch')
                         AND (COALESCE(length(CAST(json_extract(e.payload_json,'$.output') AS BLOB)),0)
                             +COALESCE(length(CAST(json_extract(e.payload_json,'$.display') AS BLOB)),0)
                             +COALESCE(length(CAST(json_extract(e.payload_json,'$.error') AS BLOB)),0))>?9
                     THEN json_set(CASE WHEN ?11 THEN json_remove(e.payload_json,'$.output','$.display','$.error','$.h_summary')
                                       ELSE json_remove(e.payload_json,'$.output','$.display','$.error') END,'$.replay_content_deferred',json('true'))
                     WHEN ?11 AND e.type='tool.state' THEN json_remove(e.payload_json,'$.h_summary')
                     ELSE e.payload_json END AS data
                 FROM selected JOIN event e ON e.gseq=selected.gseq)
                 SELECT CASE WHEN length(CAST(e.data AS BLOB))+length(CAST(e.event_id AS BLOB))+length(CAST(e.stream_id AS BLOB))+length(CAST(e.type AS BLOB))+COALESCE(length(CAST(e.operation_id AS BLOB)),0)+COALESCE(length(CAST(e.run_id AS BLOB)),0)<=?6
                 THEN json_object('event_id',e.event_id,'stream_id',e.stream_id,'seq',CAST(e.seq AS TEXT),'gseq',CAST(e.gseq AS TEXT),'type',e.type,'event_version',e.event_version,'at_ms',e.at_ms,'operation_id',e.operation_id,'run_id',e.run_id,'data',json(e.data)) END, e.part_boundaries, e.gseq
                 FROM projected e ORDER BY e.gseq")?;
            let mut out: Vec<Value>=Vec::new();let mut bytes=0;let mut last=after;let mut read=0;let mut decoded=0;let mut full=false;
            // 语句要排序，取多少行就先投影多少行。一页常常只用得上 row_limit 行，所以按需分块取：
            // 先取两倍页大小，分块合并吃掉了整块仍没装满才放大，总量仍以 scan 为上限。
            // 一次按 scan 取满时，窗口前的稀疏控制事件会让每一页都把整条流重走一遍。
            // The statement sorts, so it projects every row it selects before returning the first.
            // A page usually needs about row_limit rows, so fetch in chunks: two pages' worth first,
            // growing only when merged parts swallowed a whole chunk, still capped by scan overall.
            // Fetching scan rows at once made every page rewalk the stream for sparse control events.
            let mut cursor=after;let mut fetched=0usize;let mut requested=0u64;let mut step=row_limit.saturating_mul(2).min(scan);let mut exhausted=false;
            'chunks: while fetched<scan {
                let take=step.min(scan-fetched);
                requested+=take as u64;
                let mut rows=q.query((&streams,cursor,h,manage,take as u64,ROW_BYTES as u64,window_gseq,timeline_v1,TOOL_INLINE_BYTES as u64,older_history,compact,&excluded,child_view))?;
                let mut got=0usize;
                'physical: while let Some(r)=rows.next()? {
                    got+=1;fetched+=1;
                    let raw:Option<String>=r.get(0)?;
                    let Some(raw)=raw else {return Ok((None,last,false,read+1,decoded,requested,floor));};
                    if raw.len()>PAGE_BYTES-2048 {return Ok((None,last,false,read+1,decoded,requested,floor));}
                    let meta:Option<Vec<u8>>=r.get(1)?;
                    // 下一块从物理行自己的 gseq 接着取；切片边界始终是本页起点 / The next chunk resumes after this physical row; slicing stays bounded by the page start.
                    let physical:i64=r.get(2)?;
                    let event=serde_json::from_str::<Value>(&raw)?;
                    let bounds=EventBounds {after_gseq:after,through_gseq:Some(h),..Default::default()};
                    let logical=slice_event(event,meta.as_deref(),bounds,exact_page || !merge)?;
                    for event in logical {
                        // History's row/byte budgets are defined over the original rows.
                        if read == scan as u64 { full=true; break 'physical; }
                        let event=event?;
                        let size=if meta.is_some() {serde_json::to_vec(&event)?.len()} else {raw.len()};
                        if bytes+size>PAGE_BYTES-2048 {return Ok((Some(out),last,false,read+1,decoded,requested,floor));}
                        let gseq=event["gseq"].as_str().and_then(|s|s.parse::<u64>().ok()).ok_or_else(|| StoreError::InvalidArgument("invalid stored gseq".into()))?;
                        let added=event["data"]["text"].as_str().map_or(0,str::len);
                        if merge && out.last_mut().is_some_and(|previous|coalesce_part(previous,&event)) {
                            bytes+=added;
                        } else {
                            if out.len()>=row_limit {full=true;break 'physical;}
                            bytes+=size;out.push(event);
                        }
                        read+=1;decoded+=size as u64;last=gseq;
                    }
                    cursor=physical as u64;
                }
                if full {break 'chunks;}
                if got<take {exhausted=true;break 'chunks;}
                step=step.saturating_mul(4);
            }
            // 没取满 scan 就停下，只可能是语句没有更多行 / Stopping short of scan without filling the page means the statement ran dry.
            let done=(!full&&exhausted&&read<(scan as u64)&&out.len()<row_limit)||last==h;
            Ok((Some(out),last,done,read,decoded,requested,floor))
        })?;
        if (pending.mode != Mode::Baseline || pending.continued_baseline) && after < floor.saturating_sub(1) {
            return Err(Error::rpc(-32012, "CURSOR_EXPIRED"));
        }
        sub.metrics.rows_read += read;
        sub.metrics.rows_requested += requested;
        sub.metrics.decoded_bytes += decoded;
        let candidates = events.ok_or_else(budget)?;
        let candidate_count = candidates.len();
        let mut batch_cache = message_projection::ProjectionBatchCache::default();
        batch_cache.preload_aliases(&self.store, &candidates)?;
        let mut events = Vec::new();
        let mut projected_bytes = 2;
        let mut delivered = after;
        for mut event in candidates {
            self.project_event_with(&mut event, &mut sub.note_seqs, Some(&mut batch_cache))?;
            // 大正文和长思考通过有界分块 RPC 按需读取，引用仍保留 / Defer oversized text and reasoning to bounded content chunks, retaining the blob reference.
            bound_message(&mut event)?;
            let size = serde_json::to_vec(&event)?.len() + 1;
            if size > PAGE_BYTES - 1024 {
                return Err(budget());
            }
            // 首条事件必须放行：上面已保证单条不超限，空页会让游标原地不动、回放卡死 / Always admit the first event; an empty page would never advance the cursor.
            if !events.is_empty() && projected_bytes + size > PAGE_BYTES - 1024 {
                break;
            }
            projected_bytes += size;
            delivered = event["gseq"].as_str().ok_or_else(Error::internal)?.parse().map_err(|_| Error::internal())?;
            events.push(event);
        }
        sub.metrics.peak_page_bytes = sub.metrics.peak_page_bytes.max(projected_bytes);
        pending.after = if events.len() == candidate_count { last } else { delivered };
        pending.events_done = done && events.len() == candidate_count;
        if pending.events_done {
            pending.after = h;
        }
        Ok(events)
    }

    pub(super) fn advance(&self, sub: &mut Subscription) -> Result<Vec<Value>> {
        let Some(mut pending) = sub.pending.take() else {
            return Ok(Vec::new());
        };
        let mut events = self.page(sub, &mut pending, PAGE_ROWS)?;
        if let Some(parts) = sub.baseline_parts.as_mut() {
            parts.compact(&mut events);
        }
        let mut out = Vec::new();
        let mut bytes = 0;
        if pending.mode == Mode::Baseline {
            let mut live = Vec::new();
            let mut size = serde_json::to_vec(&events)?.len() + 1024;
            let checkpointable = sub.baseline_resumable && !events.is_empty();
            if pending.events_done && !checkpointable {
                while let Some(block) = pending.live.front() {
                    let value = serde_json::to_value(&block.block)?;
                    let n = serde_json::to_vec(&value)?.len();
                    if size + n > PAGE_BYTES {
                        break;
                    }
                    size += n;
                    live.push(value);
                    let block = pending.live.pop_front().expect("live front");
                    sub.remember_live(block);
                }
            }
            if !events.is_empty()
                || !live.is_empty()
                || pending.empty_baseline
                || (pending.events_done && pending.live.is_empty())
            {
                let mut chunk = json!({"subscription_key":sub.key,"cut_gseq":pending.cut.to_string(),"chunk_index":pending.part.to_string(),"complete":pending.events_done&&pending.live.is_empty(),"timeline":events,"live_blocks":live});
                if let Some((seq, _)) = pending.window {
                    chunk["history_before_seq"] = json!(seq.to_string());
                }
                if checkpointable {
                    let mut cp = BaselineCheckpoint {
                        cut: pending.cut,
                        after: pending.after,
                        next_part: pending.part + 1,
                        window: pending.window,
                        proof: String::new(),
                    };
                    cp.proof = self.sign_baseline(&sub.key, &cp).to_hex().to_string();
                    // Echo an opaque string: JS Numbers cannot represent all sequence numbers.
                    chunk["baseline_checkpoint"] = json!(serde_json::to_string(&cp)?);
                }
                let frame = notify("subscription.snapshot", chunk);
                bytes += frame.to_string().len();
                out.push(frame);
                pending.part += 1;
                pending.empty_baseline = false;
            }
        } else {
            for e in events {
                let message = notify("event", e);
                bytes += message.to_string().len();
                out.push(message);
            }
            if pending.events_done {
                while let Some(block) = pending.live.front() {
                    let delta = if sub.live_deltas && pending.mode == Mode::Tail {
                        sub.live_bases.get(&block.message_id).and_then(|base| block.delta(base))
                    } else {
                        None
                    };
                    let message = if let Some(delta) = delta {
                        notify("stream.delta", serde_json::to_value(delta)?)
                    } else {
                        notify("stream.snapshot", serde_json::to_value(&block.block)?)
                    };
                    let n = message.to_string().len();
                    if bytes + n > BATCH_BYTES - 1024 {
                        break;
                    }
                    bytes += n;
                    out.push(message);
                    let block = pending.live.pop_front().expect("live front");
                    sub.remember_live(block);
                }
            }
        }
        if pending.events_done && pending.live.is_empty() {
            {
                let state = self.state.lock().expect("dispatcher");
                sub.live_bases.retain(|id, _| state.live.contains_key(id));
            }
            if pending.mode != Mode::Tail {
                let m = notify(
                    "subscription.synced",
                    json!({"subscription_key":sub.key,"gseq":pending.cut.to_string(),"log_epoch":self.log_epoch}),
                );
                bytes += m.to_string().len();
                out.push(m);
            } else if pending.cut != sub.through {
                let m = notify(
                    "subscription.watermark",
                    json!({"subscription_key":sub.key,"gseq":pending.cut.to_string(),"log_epoch":self.log_epoch}),
                );
                bytes += m.to_string().len();
                out.push(m);
            }
            sub.through = pending.cut;
            sub.baseline_parts = None;
            sub.note_seqs = None;
        } else {
            sub.pending = Some(pending);
        }
        let batch_bytes = bytes;
        if batch_bytes > BATCH_BYTES {
            return Err(budget());
        }
        sub.metrics.peak_batch_bytes = sub.metrics.peak_batch_bytes.max(batch_bytes);
        Ok(out)
    }

    pub fn poll(&self, sub: &mut Subscription) -> Result<Vec<Value>> {
        if sub.pending.is_none() {
            let (h, floor) = self.cut(false)?;
            if sub.through < floor.saturating_sub(1) {
                return Err(Error::rpc(-32012, "CURSOR_EXPIRED"));
            }
            if h < sub.through {
                return Err(Error::rpc(-32011, "RESET_REQUIRED"));
            }
            let live = {
                let state = self.state.lock().expect("dispatcher");
                Self::freeze_live(&state, sub, true)?
            };
            sub.pending = Some(Pending {
                cut: h,
                after: sub.through,
                mode: Mode::Tail,
                exact_page: false,
                window: None,
                events_done: h == sub.through,
                live,
                part: 0,
                empty_baseline: false,
                continued_baseline: false,
            });
        }
        self.advance(sub)
    }
}
