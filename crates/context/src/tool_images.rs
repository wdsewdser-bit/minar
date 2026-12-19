//! Compact archived placeholders for expired tool images folded in active windows or tower transitions.
use harness_types::ToolImage;
pub(crate) fn folded(mut text: String, images: Vec<ToolImage>) -> String {
    for image in images {
        text.push_str(&format!(
            "
[截图已归档] {}",
            image.placeholder()
        ));
    }
    text
}
