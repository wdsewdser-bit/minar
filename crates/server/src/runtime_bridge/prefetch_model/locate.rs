//! Looks for places in the files of the workspace.

use super::*;

/// The places that the newest tracebacks name, among the candidates. Decodes nested run_code JSON output first.
pub(in crate::runtime_bridge) fn prefetch_stack_seeds(
    outputs: &[String],
    candidates: &[String],
) -> Vec<SliceCoordinate> {
    const MAX_SEEDS: usize = 8;
    let mut coords = Vec::new();
    let mut seen = BTreeSet::new();
    let mut by_path: Option<HashMap<String, Vec<usize>>> = None;
    for output in outputs.iter().rev() {
        let mut decoded = vec![output.clone()];
        // Event excerpts carry a header before the JSON result.
        if let Some(json) = output.find('{').and_then(|i| serde_json::from_str::<Value>(&output[i..]).ok()) {
            decoded.extend(prefetch_context::json_texts(&json, usize::MAX));
        }
        for text in decoded {
            for line in text.lines().rev() {
                let Some(frame) = line.trim().strip_prefix("File \"") else {
                    continue;
                };
                let Some((path, rest)) = frame.split_once("\", line ") else {
                    continue;
                };
                let Some(n) =
                    rest.split(',').next().and_then(|s| s.parse::<u32>().ok()).filter(|n| *n > 0 && *n <= 1_000_000)
                else {
                    continue;
                };
                let framed = path.replace('\\', "/").to_ascii_lowercase();
                // Built for the first frame only: most outputs have none, and a repository can have many files.
                let by_path = by_path.get_or_insert_with(|| {
                    let mut index: HashMap<String, Vec<usize>> = HashMap::new();
                    for (i, candidate) in candidates.iter().enumerate() {
                        index.entry(candidate.replace('\\', "/").to_ascii_lowercase()).or_default().push(i);
                    }
                    index
                });
                // The program may have run elsewhere, so every tail of its path can be the one in this workspace.
                let tails = framed.match_indices('/').map(|(i, _)| &framed[i + 1..]);
                let mut found: Vec<usize> = std::iter::once(framed.as_str())
                    .chain(tails)
                    .filter_map(|tail| by_path.get(tail))
                    .flatten()
                    .copied()
                    .collect();
                found.sort_unstable();
                for candidate in found.into_iter().map(|i| &candidates[i]) {
                    if seen.insert((candidate.clone(), n)) {
                        coords.push(SliceCoordinate {
                            path: candidate.clone(),
                            start_line: n.saturating_sub(12).max(1),
                            end_line: n.saturating_add(12),
                            reason: "recent traceback frame".into(),
                        });
                    }
                }
                if coords.len() >= MAX_SEEDS {
                    coords.truncate(MAX_SEEDS);
                    return coords;
                }
            }
        }
    }
    coords
}

impl ProviderPrefetchModel {
    /// The local mode: whatever the words of the request find in the candidates.
    pub(super) async fn run_local_locate(&self, prompt: &PrefetchPrompt, candidates: &[String]) -> PrefetchDecision {
        let slices =
            self.locate_ranked(prompt, candidates, harness_runtime::prefetch_locate::locate_in_workspace).await;
        if slices.is_empty() {
            return PrefetchDecision::Pass;
        }
        PrefetchDecision::Prefetch { slices }
    }

    /// The places that the user, or else a traceback in `outputs`, names by file and line.
    pub(super) async fn locate_exact(
        &self,
        prompt: &PrefetchPrompt,
        outputs: &[String],
    ) -> (Vec<SliceCoordinate>, Vec<HotFile>) {
        let (root, files) = (self.workspace_root.clone(), hot_paths(prompt));
        let (user_text, outputs) = (prompt.user_text.clone(), outputs.to_vec());
        off_worker(move || {
            let (mut exact, explicit_files) =
                harness_runtime::prefetch_precise::locate_with_explicit_revisions(&root, &files, &user_text);
            if exact.is_empty() {
                exact = prefetch_stack_seeds(&[user_text], &files);
            }
            if exact.is_empty() {
                exact = prefetch_stack_seeds(&outputs, &files);
            }
            (exact, explicit_files)
        })
        .await
    }

    /// Searches the ranked files off the async worker, and notes what the search cost and found.
    pub(super) async fn locate_ranked(
        &self,
        prompt: &PrefetchPrompt,
        candidates: &[String],
        search: impl FnOnce(&Path, &[String], &str, &str) -> (Vec<SliceCoordinate>, Vec<String>) + Send + 'static,
    ) -> Vec<SliceCoordinate> {
        let started = std::time::Instant::now();
        let (root, files) = (self.workspace_root.clone(), candidates.to_vec());
        let (user_text, ledger) = (prompt.user_text.clone(), prompt.ledger_and_notes.clone());
        let (slices, diagnostics) = off_worker(move || search(&root, &files, &user_text, &ledger)).await;
        let mut t = self.timings.lock().expect("timings");
        t.locate_ms = started.elapsed().as_millis() as u64;
        t.locate_candidates = candidates.len() as u64;
        t.locate_slices = slices.len() as u64;
        t.locate_diagnostics = diagnostics.len() as u64;
        slices
    }
}

pub(super) fn hot_paths(prompt: &PrefetchPrompt) -> Vec<String> {
    prompt.hot_files.iter().map(|f| f.path.clone()).collect()
}
