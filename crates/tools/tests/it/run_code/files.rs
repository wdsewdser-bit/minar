//! The file tools as a script sees them.

use std::fs;

use harness_tools::BatchOptions;
use serde_json::json;

use super::support::Scripts;

#[test]
fn a_script_reads_searches_and_changes_only_its_workspace() {
    let mut scripts = Scripts::new();
    scripts.write("../outside.txt", "FORBIDDEN\n");
    scripts.write("alpha.txt", "line1\nline2\nline3\n");
    scripts.gateway.begin_batch(BatchOptions::default()).unwrap();
    let value = scripts.value(
        "const read = await h.read('alpha.txt');
        const hunk = { start: 2, end: 2, old_anchor: 'line2', new_text: 'line2-edited' };
        const edited = await h.edit('alpha.txt', [hunk], { expected_rev: read.rev_short });
        const written = await h.write('sub/beta.txt', 'hello-beta\\n');
        const codeOf = (call) => call.then(() => null, (error) => error.code);
        return {
            before: read.content,
            changed: edited.after_rev_short !== read.rev_short,
            written: written.path,
            hits: (await h.grep('line2-edited')).returned_count,
            files: (await h.glob('**/*.txt')).files.sort(),
            outside: await codeOf(h.read('../outside.txt')),
            stale: await codeOf(h.edit('alpha.txt', [hunk], { expected_rev: read.rev_short })),
        };",
    );
    let expected = json!({"before": "line1\nline2\nline3\n", "changed": true, "written": "sub/beta.txt", "hits": 1,
        "files": ["alpha.txt", "sub/beta.txt"], "outside": "PATH_ESCAPE", "stale": "STALE_REVISION"});
    assert_eq!(value, expected);
    assert_eq!(scripts.gateway.commit_batch().unwrap().changes.len(), 2);
    let text = |path: &str| fs::read_to_string(scripts.workspace.join(path)).unwrap();
    assert_eq!(text("alpha.txt"), "line1\nline2-edited\nline3\n");
    assert_eq!(text("sub/beta.txt"), "hello-beta\n");
}

#[test]
fn a_refusal_that_a_script_does_not_catch_ends_it_with_the_code_of_the_refusal() {
    let mut scripts = Scripts::new();
    let error = scripts.run("await h.read('../outside.txt'); await h.write('never.txt', 'x');").error.unwrap();
    assert_eq!(error.code, "PATH_ESCAPE", "{error:?}");
    assert!(!scripts.workspace.join("never.txt").exists());
}

#[test]
fn read_many_gives_what_single_reads_give_in_the_same_order() {
    let mut scripts = Scripts::new();
    scripts.write("a", "a\r\n中文\r\nend");
    scripts.write("b.rs", "pub fn answer() {}\n");
    let value = scripts.value(
        "const reads = [{ path: 'b.rs', outline_only: true }, { path: 'a', start: 2, end: 2 }];
        const single = await Promise.all([...reads.map(({ path, ...rest }) => h.read(path, rest)), h.read('b.rs')]);
        const many = await h.read_many([...reads, 'b.rs']);
        return { single, many, text: many[1].content };",
    );
    let many = &value["many"];
    assert_eq!(many, &value["single"]);
    assert_eq!((many.as_array().unwrap().len(), &value["text"]), (3, &json!("中文\r\n")));
    assert_eq!(many[1]["numbered_content"], "2: 中文");
    assert!(many[1].get("content").is_none());

    let code = "await h.read_many(['a', { path: 'b.rs', content: 'not a write' }]); await h.write('never', 'x');";
    assert_eq!(scripts.run(code).error.unwrap().code, "INVALID_ARGUMENT");
    assert!(!scripts.workspace.join("never").exists());
}
