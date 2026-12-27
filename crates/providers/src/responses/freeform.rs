//! Programs as plain text.
//!
//! The arguments of a function call are JSON, and the models of OpenAI write that JSON themselves. A program in it gets a
//! backslash in front of every quote and every line break. That makes it about a sixth longer, and a backslash that the
//! model forgets ends the program too early. A custom tool takes the text as it is.

use std::collections::HashSet;

use harness_types::{decode_tool_arguments, unusable_tool_arguments};
use serde_json::{json, Map, Value};

/// The tool that takes a program, and its argument that holds it.
const TOOL: &str = "run_code";
const PROGRAM: &str = "code";
/// The other tools that a program can use. A custom tool call is always the only call of its answer, so without them each
/// of these calls would need an answer of its own.
const IN_PROGRAMS: [&str; 5] = ["job", "history", "ledger_append", "ledger_read", "context"];

/// Lets the model write its programs as text, and shows it the earlier ones like that. The rest stays as it is.
pub(crate) fn encode(payload: &mut Value) {
    if let Some(tools) = payload.get_mut("tools").and_then(Value::as_array_mut) {
        let offered = |name: &&str| tools.iter().any(|tool| tool["name"] == *name);
        let in_programs: Vec<&str> = IN_PROGRAMS.into_iter().filter(offered).collect();
        for tool in tools.iter_mut().filter(|tool| tool["name"] == TOOL) {
            *tool = text_tool(tool, &in_programs);
        }
    }
    let mut programs = HashSet::new();
    for item in payload.get_mut("input").and_then(Value::as_array_mut).into_iter().flatten() {
        let call_id = item["call_id"].as_str().unwrap_or_default().to_owned();
        match item["type"].as_str() {
            Some("function_call") if item["name"] == TOOL => {
                let arguments = decode_tool_arguments(item["arguments"].as_str().unwrap_or_default());
                let input = text_of(&arguments);
                *item = json!({ "type": "custom_tool_call", "call_id": call_id, "name": TOOL, "input": input });
                programs.insert(call_id);
            }
            // Another channel may have used the same id again.
            Some("function_call") => {
                programs.remove(&call_id);
            }
            Some("function_call_output") if programs.contains(&call_id) => {
                item["type"] = json!("custom_tool_call_output");
            }
            _ => {}
        }
    }
}

/// The tool, but its input is the program. A custom tool has no other arguments, so its text says how to set them.
fn text_tool(tool: &Value, in_programs: &[&str]) -> Value {
    let mut options = tool["parameters"]["properties"].as_object().cloned().unwrap_or_default();
    options.remove(PROGRAM);
    let general = tool["description"].as_str().unwrap_or_default();
    let mut description = format!(
        "{general}\n\nOne answer holds at most one program, and no other tool call beside it, whatever is said above about \
         several calls. Text can come before the program: that is the place for a word on your progress.",
    );
    if let Some(example) = in_programs.iter().find(|name| **name == "ledger_append").or(in_programs.first()) {
        description.push_str(&format!(
            " So do not spend an answer on a tool that the program can use as well: {} are there as h.{example}({{...}}) and \
             so on, with the arguments of the tool of that name. They return its result as an object and throw where it \
             reports an error. Call them in the program that does the work.",
            in_programs.join(", "),
        ));
    }
    if in_programs.contains(&"job") {
        description.push_str(
            " A wait of h.job ends before the timeout_ms of the program does. For a longer wait use the tool itself.",
        );
    }
    description.push_str(&format!(
        "\n\nInput: only the program, as plain text: no JSON, no quotes around it, no code fence. To set options, put them \
         as JSON into a comment on the first line: // @options: {{\"name\": value}}. The options are:\n{}",
        Value::Object(options),
    ));
    json!({ "type": "custom", "name": TOOL, "description": description })
}

/// What the model writes for these arguments.
fn text_of(arguments: &Value) -> String {
    let mut options = arguments.as_object().cloned().unwrap_or_default();
    match options.remove(PROGRAM) {
        Some(Value::String(program)) if options.is_empty() => program,
        Some(Value::String(program)) => format!("// @options: {}\n{program}", Value::Object(options)),
        // There is no program, as in a call that was cut off.
        _ => arguments.to_string(),
    }
}

/// The arguments that the text of a call stands for.
pub(crate) fn arguments_of(text: &str) -> Value {
    // No program is a JSON object, so this must be the arguments.
    if let Ok(arguments @ Value::Object(_)) = serde_json::from_str(text) {
        return arguments;
    }
    let (first_line, program) = text.trim_start().split_once('\n').unwrap_or((text.trim(), ""));
    let Some(options) = options_in(first_line) else {
        return if text.trim().is_empty() { json!({}) } else { json!({ PROGRAM: text }) };
    };
    match serde_json::from_str::<Map<String, Value>>(options) {
        Ok(mut arguments) => {
            arguments.insert(PROGRAM.to_owned(), json!(program));
            Value::Object(arguments)
        }
        Err(error) => unusable_tool_arguments(error, text.len()),
    }
}

fn options_in(line: &str) -> Option<&str> {
    let options = line.strip_prefix("//")?.trim_start().strip_prefix("@options")?.trim_start();
    Some(options.strip_prefix(':').unwrap_or(options))
}

#[cfg(test)]
mod tests {
    use harness_types::invalid_tool_arguments;

    use super::*;

    #[test]
    fn a_program_is_written_as_text_and_read_as_arguments() {
        let cut_off = decode_tool_arguments("{\"code\":\"a");
        for (arguments, text) in [
            (json!({"code": "a(\"b\");\n\n"}), "a(\"b\");\n\n"),
            (
                json!({"maxChars": 5000, "code": "a\nb", "background": true}),
                "// @options: {\"background\":true,\"maxChars\":5000}\na\nb",
            ),
            (cut_off.clone(), &cut_off.to_string()),
            (json!({"code": 1}), "{\"code\":1}"),
            (json!({}), "{}"),
        ] {
            assert_eq!(text_of(&arguments), text);
            assert_eq!(arguments_of(text), arguments, "{text}");
        }
    }

    #[test]
    fn options_count_in_every_form_that_a_model_may_choose() {
        let arguments = json!({"code": "a", "maxChars": 5000});
        for text in [
            "// @options: {\"maxChars\": 5000}\r\na",
            "\n//@options {\"maxChars\":5000}\na",
            "{\"code\": \"a\", \"maxChars\": 5000}",
        ] {
            assert_eq!(arguments_of(text), arguments, "{text}");
        }
        let broken = arguments_of("// @options: {maxChars: 5000}\na");
        assert!(invalid_tool_arguments(&broken).is_some(), "the program does not run without them: {broken}");
        for program in ["// options: none\na", "a // @options: {}", "{ a }"] {
            assert_eq!(arguments_of(program), json!({"code": program}));
        }
        assert_eq!(arguments_of(" \n"), json!({}));
    }

    #[test]
    fn only_programs_become_text_in_a_request() {
        let call = |id: &str, name: &str, arguments: &str| json!({"type": "function_call", "call_id": id, "name": name, "arguments": arguments});
        let result = |id: &str, output: Value| json!({"type": "function_call_output", "call_id": id, "output": output});
        let tool = |name: &str| {
            json!({"type": "function", "name": name, "description": "Says what.", "strict": false, "parameters": {
                "type": "object", "properties": {"code": {"type": "string"}, "maxChars": {"type": "integer"}}, "required": ["code"],
            }})
        };
        let picture = json!([{"type": "input_image", "image_url": "data:"}]);
        let mut payload = json!({
            "model": "m",
            "tools": [tool("read"), tool("run_code")],
            "input": [
                {"type": "message", "role": "user", "content": []},
                call("1", "run_code", "{\"code\":\"a\\nb\"}"), call("2", "read", "{}"),
                result("2", json!("two")), result("1", picture.clone()),
                call("1", "read", "{}"), result("1", json!("the same id again")),
            ],
        });
        encode(&mut payload);
        let text = payload["tools"][1]["description"].take();
        let text = text.as_str().unwrap();
        assert!(
            text.starts_with("Says what.\n\nOne answer holds at most one program") && !text.contains("h.job"),
            "{text}"
        );
        assert!(text.ends_with(":\n{\"maxChars\":{\"type\":\"integer\"}}"), "{text}");
        let expected = json!({
            "model": "m",
            "tools": [tool("read"), {"type": "custom", "name": "run_code", "description": null}],
            "input": [
                {"type": "message", "role": "user", "content": []},
                {"type": "custom_tool_call", "call_id": "1", "name": "run_code", "input": "a\nb"}, call("2", "read", "{}"),
                result("2", json!("two")), {"type": "custom_tool_call_output", "call_id": "1", "output": picture},
                call("1", "read", "{}"), result("1", json!("the same id again")),
            ],
        });
        assert_eq!(payload, expected);
        let mut without_either = json!({"model": "m"});
        encode(&mut without_either);
        assert_eq!(without_either, json!({"model": "m"}));
    }

    #[test]
    fn a_program_is_told_which_other_tools_of_the_request_it_can_use() {
        let text = |others: &[&str]| {
            let tools: Vec<Value> = ["run_code"].iter().chain(others).map(|name| json!({"name": name})).collect();
            let mut payload = json!({ "tools": tools });
            encode(&mut payload);
            payload["tools"][0]["description"].as_str().unwrap().to_owned()
        };
        let all = text(&["context", "ledger_append", "subagent", "job"]);
        assert!(all.contains("job, ledger_append, context are there as h.ledger_append({...})"), "{all}");
        assert!(all.contains("A wait of h.job ends before the timeout_ms") && !all.contains("subagent"), "{all}");
        let one = text(&["history"]);
        assert!(one.contains("history are there as h.history({...})") && !one.contains("h.job"), "{one}");
        assert!(!text(&["subagent"]).contains("are there as"));
    }

    #[test]
    fn the_text_of_the_tool_names_every_option() {
        let tools = harness_types::tool_schema::bridge_tool_definitions(false, false, false, false);
        let tool = tools.iter().find(|tool| tool["name"] == TOOL).unwrap();
        assert_eq!(tool["parameters"]["required"], json!([PROGRAM]), "a custom tool cannot require another argument");
        let text = text_tool(tool, &IN_PROGRAMS);
        let options = text["description"].as_str().unwrap().lines().last().unwrap();
        let mut options: Map<String, Value> = serde_json::from_str(options).unwrap();
        assert!(!options.is_empty() && !options.contains_key(PROGRAM));
        options.insert(PROGRAM.to_owned(), tool["parameters"]["properties"][PROGRAM].clone());
        assert_eq!(Value::Object(options), tool["parameters"]["properties"]);
    }
}
