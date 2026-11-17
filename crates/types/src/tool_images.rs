//! References carried only by trusted host image producers, never reconstructed from tool text.
use crate::BlobRef;
use serde::{Deserialize, Serialize};
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolImage {
    pub blob: BlobRef,
    pub path: String,
    pub width: u32,
    pub height: u32,
}
impl ToolImage {
    pub fn placeholder(&self) -> String {
        format!(
            "截图已保存：{}，{}x{}，模型不可见",
            self.path, self.width, self.height
        )
    }
}
