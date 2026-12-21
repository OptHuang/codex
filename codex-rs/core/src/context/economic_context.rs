use super::ContextualUserFragment;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ContentItemKind;
use codex_protocol::models::input_text;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EconomicContextIntro {
    pub(crate) text: String,
}

impl ContextualUserFragment for EconomicContextIntro {
    fn content_kind(&self) -> ContentItemKind {
        ContentItemKind("economic_context.intro".to_string())
    }

    fn role(&self) -> &'static str {
        "developer"
    }

    fn markers(&self) -> (&'static str, &'static str) {
        Self::type_markers()
    }

    fn type_markers() -> (&'static str, &'static str) {
        ("<economic_context>\n", "\n</economic_context>")
    }

    fn body(&self) -> ContentItem {
        input_text(&self.text)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EconomicContextReminder {
    pub(crate) text: String,
}

impl ContextualUserFragment for EconomicContextReminder {
    fn content_kind(&self) -> ContentItemKind {
        ContentItemKind("economic_context.reminder".to_string())
    }

    fn role(&self) -> &'static str {
        "developer"
    }

    fn markers(&self) -> (&'static str, &'static str) {
        Self::type_markers()
    }

    fn type_markers() -> (&'static str, &'static str) {
        ("<economic_reminder>\n", "\n</economic_reminder>")
    }

    fn body(&self) -> ContentItem {
        input_text(&self.text)
    }
}
