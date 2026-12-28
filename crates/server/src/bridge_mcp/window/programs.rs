//! The programs of a finished batch as pictures. The bridge of Claude puts them into the transcript of the CLI.

use super::*;
use crate::text_picture::{draw_program, PRINTED_NOTE, PROGRAM_IN_PICTURES, PROGRAM_NOTE};

impl WindowTurn {
    /// The reply has the blocks to put before the result of each program that is worth drawing. The rules for reading
    /// them stand apart, because only the bridge knows which of the programs it shows first.
    pub(super) async fn draw_programs(&self, reg: &SessionMcpRegistration, args: &Value) -> Result<Value, String> {
        let nothing = json!({"programs": []});
        let Some(billing) = reg.text_pictures.filter(|_| reg.program_pictures) else { return Ok(nothing) };
        let text = |value: &Value| value.as_str().map(str::to_owned);
        let programs: Vec<_> = args["programs"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|program| Some((text(&program["id"])?, text(&program["code"])?)))
            .collect();
        let draw = move || {
            programs.into_iter().filter_map(|(id, code)| Some((id, draw_program(&code, billing)?))).collect::<Vec<_>>()
        };
        let drawn = tokio::task::spawn_blocking(draw).await.map_err(|e| e.to_string())?;
        if drawn.is_empty() {
            return Ok(nothing);
        }
        let window = self.window_id().await;
        let rules = {
            let mut shown = reg.shown.lock().expect("shown lines");
            shown.enter(Some(&window));
            shown.new_rules(drawn.iter().flat_map(|(_, drawn)| drawn.rules.iter().copied()).collect())
        };
        let programs: Vec<_> = drawn
            .into_iter()
            .map(|(id, drawn)| {
                let mut blocks = vec![json!({"type":"text","text":format!("{PROGRAM_NOTE}{}", drawn.pieces)})];
                blocks.extend(drawn.pages.iter().map(|page| {
                    let data = harness_providers::encode_base64(page);
                    json!({"type":"image","source":{"type":"base64","media_type":"image/png","data":data}})
                }));
                blocks.push(json!({"type":"text","text":PRINTED_NOTE}));
                json!({"id":id,"blocks":blocks})
            })
            .collect();
        Ok(json!({"programs":programs,"note":PROGRAM_IN_PICTURES,"rules":rules.join(" ")}))
    }
}
