//! Keep multimodal user input separate from its text-only decision/title projection.
use crate::actor::TurnRequest;
use harness_types::events::Block;
impl TurnRequest {
    pub fn with_content(mut self, blocks: Vec<Block>) -> Self {
        self.user_content = blocks;
        self
    }
    pub fn content_blocks(&self) -> Vec<Block> {
        if self.user_content.is_empty() {
            vec![Block::Text {
                text: self.user_input.clone(),
            }]
        } else {
            self.user_content.clone()
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn image_only_survives_serialization() {
        let b = Block::Image {
            blob: harness_types::events::BlobRef::from_bytes(b"png", "image/png"),
            alt_text: None,
        };
        let r = TurnRequest::new("").with_content(vec![b.clone()]);
        let restored: TurnRequest =
            serde_json::from_str(&serde_json::to_string(&r).unwrap()).unwrap();
        assert_eq!(restored.content_blocks(), vec![b]);
        assert!(restored.user_input.is_empty());
    }
}
