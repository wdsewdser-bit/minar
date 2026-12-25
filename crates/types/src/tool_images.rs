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
    /// Where the picture is saved.
    pub fn caption(&self) -> String {
        format!("截图已保存：{}，{}x{}", self.path, self.width, self.height)
    }

    /// Stands in for the picture when the model cannot see it.
    pub fn placeholder(&self) -> String {
        format!("{}，模型不可见", self.caption())
    }
}
