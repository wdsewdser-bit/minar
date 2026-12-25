//! The lines that make up the outline of a file: one pattern per family of languages, chosen by the extension.

use regex::Regex;
use std::{path::Path, sync::LazyLock};

const RUST: &str = r#"(?x)
    ^\s* (?:pub(?:\([^)]*\))?\s+)? (?:(?:default|const|async|safe|unsafe|extern(?:\s+"[^"]*")?)\s+)*
        (?: (?:fn|struct|enum|union|trait|mod|type)\s+\w | impl\b | macro_rules! )
    | ^(?:pub(?:\([^)]*\))?\s+)? (?:const|static)\s"#;
const PYTHON: &str = r"^\s*(?:async\s+)?(?:def|class)\s+\w";
const GO: &str = r"^(?:func|type|var|const)\b";
const SCRIPT: &str = r"(?x)
    ^\s* (?:export\s+)? (?:default\s+)? (?:declare\s+)? (?:abstract\s+)?
        (?: (?:async\s+)?function\b\s*\*?\s*[\w$(] | class\s | (?:interface|type|namespace|(?:const\s+)?enum)\s+[\w$] )
    | ^export\s+(?:default|(?:declare\s+)?(?:const|let|var))\s
    | ^(?:const|let|var)\s+[\w$]+\s*(?::[^=]*)?=\s*(?:async\s*)?(?: function\b | \([^)]*\)\s*(?::[^=]*)?=> | [\w$]+\s*=> )";
const MARKDOWN: &str = r"^\#{1,6}\s+\S";
/// Any other language: the usual keywords, methods with a visibility, shell functions.
const OTHER: &str = r"(?x)
    ^\s* (?:(?:pub(?:\([^)]*\))?|public|private|protected|internal|static|final|abstract|sealed|partial|open|override|async|export|const)\s+)*
        (?: (?:fn|func|fun|function|def|class|struct|enum|interface|trait|mod|module|namespace|record|type|protocol|impl)\s+[\w$] | impl< )
    | ^\s*(?:public|private|protected|internal)\s[^;=(]*\(
    | ^[\w.-]+\s*\(\)\s*\{?\s*$";

/// Picks the outline lines of one file, which must be passed in order.
pub(crate) struct Outline {
    symbol: &'static Regex,
    markdown: bool,
    /// Inside a code block of a Markdown file, where `# note` is a comment and no heading.
    fenced: bool,
}

impl Outline {
    pub(crate) fn of(path: &Path) -> Self {
        macro_rules! pattern {
            ($source:ident) => {{
                static REGEX: LazyLock<Regex> = LazyLock::new(|| Regex::new($source).expect("outline pattern"));
                &*REGEX
            }};
        }
        let extension = path.extension().and_then(|e| e.to_str()).unwrap_or_default().to_ascii_lowercase();
        let markdown = matches!(extension.as_str(), "md" | "mdx" | "markdown");
        let symbol = match extension.as_str() {
            _ if markdown => pattern!(MARKDOWN),
            "rs" => pattern!(RUST),
            "py" | "pyi" => pattern!(PYTHON),
            "go" => pattern!(GO),
            "js" | "jsx" | "mjs" | "cjs" | "ts" | "tsx" | "mts" | "cts" => pattern!(SCRIPT),
            _ => pattern!(OTHER),
        };
        Self { symbol, markdown, fenced: false }
    }

    pub(crate) fn takes(&mut self, line: &str) -> bool {
        let text = line.trim_start();
        if self.markdown && (text.starts_with("```") || text.starts_with("~~~")) {
            self.fenced = !self.fenced;
            return false;
        }
        !self.fenced && self.symbol.is_match(line)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The lines marked with `>` are the outline, all others are not.
    #[track_caller]
    fn check(file: &str, text: &str) {
        let mut outline = Outline::of(Path::new(file));
        for marked in text.lines() {
            let (wanted, line) = match marked.strip_prefix('>') {
                Some(line) => (true, line),
                None => (false, marked.strip_prefix(' ').unwrap_or(marked)),
            };
            assert_eq!(outline.takes(line), wanted, "{file}: {line:?}");
        }
    }

    #[test]
    fn rust_items_of_any_visibility_are_in_the_outline() {
        check(
            "lib.rs",
            concat!(
                ">pub(crate) fn a() {\n",
                ">pub(super) async fn b() {\n",
                ">unsafe fn c() {\n",
                ">pub unsafe extern \"C\" fn d() {\n",
                ">macro_rules! e {\n",
                ">const F: usize = 1;\n",
                ">pub static G: AtomicUsize = AtomicUsize::new(0);\n",
                ">impl<T> H for I<T> {\n",
                ">    pub const fn j(&self) {\n",
                "         const LOCAL: usize = 1;\n",
                "         let fn_name = 1;\n",
                "         implement();\n",
                " // fn comment\n",
                ">pub(in crate::k) mod l {\n",
            ),
        );
    }

    #[test]
    fn python_functions_and_classes_are_in_the_outline() {
        check("a.py", ">class A(B):\n>    def b(self):\n>    async def c(self):\n         default = 1\n>def d():\n     classes = []\n");
    }

    #[test]
    fn go_top_level_declarations_are_in_the_outline() {
        check(
            "a.go",
            " package a\n>func (r *R) Get() error {\n     var x = 1\n>type R struct {\n>var (\n     functional()\n",
        );
    }

    #[test]
    fn exports_and_functions_of_scripts_are_in_the_outline() {
        check(
            "a.ts",
            concat!(
                ">export const A = 1;\n",
                ">export default function b() {\n",
                ">export abstract class C {\n",
                ">export default defineConfig({\n",
                ">const d = async (x: number): Promise<void> => {\n",
                ">const e = (x) => x;\n",
                ">interface F {\n",
                ">export enum G {\n",
                ">function* h() {\n",
                ">  async function i() {\n",
                " const j = compute(1);\n",
                "   const k = () => 1;\n",
                " functional(1);\n",
                "   class=\"button\"\n",
            ),
        );
    }

    #[test]
    fn headings_of_markdown_are_in_the_outline_but_comments_in_code_blocks_are_not() {
        check("README.MD", ">## A\n #B\n ```sh\n # comment\n ```\n>### C\n text # d\n");
    }

    #[test]
    fn other_languages_use_the_common_keywords() {
        check("A.java", ">public final class A {\n>  public static void main(String[] args) {\n     private int x = f();\n     return g();\n");
        check("a.sh", ">build_all() {\n   echo a\n>function b {\n");
        check("a.unknown", ">pub fn a() {\n>impl<T> B for C {\n>export class D {\n typed\n");
    }
}
