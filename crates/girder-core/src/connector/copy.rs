//! Plugins-page phrases the Host renders into `LocalizedText`.
//!
//! Upstream keeps these dictionaries beside each plugin (`src/locales.ts`). The browser picks a
//! language and falls back to English. This build serves the eight languages those dictionaries
//! ship: English, Chinese, Japanese, Spanish, French, German, Russian, and Portuguese. The
//! `locale/*.json` files next to the plugins are package titles, not these page strings.

use std::collections::BTreeMap;

use serde_json::{Map, Value};

/// Languages the connector dictionaries ship, in the order a missing key falls back through.
pub const LANGUAGES: &[&str] = &["en", "zh", "ja", "es", "fr", "de", "ru", "pt"];

/// One plugin's page phrases, keyed by language then by phrase.
pub struct Phrases {
    by_lang: BTreeMap<String, BTreeMap<String, String>>,
}

impl Phrases {
    /// One key in every shipped language, with `{name}` placeholders filled from `params`.
    ///
    /// A placeholder with no value is left as written, matching upstream `accountText`. A language
    /// that omits the key uses the English phrase.
    #[must_use]
    pub fn text(&self, key: &str, params: &[(&str, &str)]) -> Value {
        let english = self
            .by_lang
            .get("en")
            .and_then(|map| map.get(key))
            .map(String::as_str)
            .unwrap_or(key);
        let mut object = Map::new();
        for lang in LANGUAGES {
            let raw = self
                .by_lang
                .get(*lang)
                .and_then(|map| map.get(key))
                .map(String::as_str)
                .unwrap_or(english);
            object.insert((*lang).to_owned(), Value::String(fill(raw, params)));
        }
        Value::Object(object)
    }
}

/// Nested MCP connector copy (`title`, `detail.connected`, …) in every shipped language.
pub struct McpPhrases {
    value: Value,
}

impl McpPhrases {
    /// Walks `path` to a language leaf.
    #[must_use]
    pub fn text(&self, path: &[&str]) -> Value {
        let mut cursor = &self.value;
        for key in path {
            cursor = cursor.get(*key).unwrap_or(&Value::Null);
        }
        let english = cursor.get("en").and_then(Value::as_str).unwrap_or("");
        let mut object = Map::new();
        for lang in LANGUAGES {
            let raw = cursor.get(*lang).and_then(Value::as_str).unwrap_or(english);
            object.insert((*lang).to_owned(), Value::String(raw.to_owned()));
        }
        Value::Object(object)
    }
}

/// A Host sentence that upstream does not translate, with Chinese beside English.
#[must_use]
pub fn localized(en: &str, zh: &str) -> Value {
    let mut object = Map::new();
    for lang in LANGUAGES {
        let text = if *lang == "zh" { zh } else { en };
        object.insert((*lang).to_owned(), Value::String(text.to_owned()));
    }
    Value::Object(object)
}

fn fill(template: &str, params: &[(&str, &str)]) -> String {
    let mut out = template.to_owned();
    for (name, value) in params {
        out = out.replace(&format!("{{{name}}}"), value);
    }
    out
}

fn flat(raw: &str) -> Phrases {
    let value: Value = serde_json::from_str(raw).expect("connector copy json");
    let mut by_lang = BTreeMap::new();
    if let Some(object) = value.as_object() {
        for (lang, dict) in object {
            by_lang.insert(lang.clone(), map(Some(dict)));
        }
    }
    Phrases { by_lang }
}

fn map(value: Option<&Value>) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let Some(object) = value.and_then(Value::as_object) else {
        return out;
    };
    for (key, item) in object {
        if let Some(text) = item.as_str() {
            out.insert(key.clone(), text.to_owned());
        }
    }
    out
}

fn nested(raw: &str) -> McpPhrases {
    McpPhrases {
        value: serde_json::from_str(raw).expect("connector mcp copy json"),
    }
}

/// Feishu page phrases. Upstream `packages/connector/feishu/src/locales.ts`.
#[must_use]
pub fn feishu() -> &'static Phrases {
    static CELL: std::sync::OnceLock<Phrases> = std::sync::OnceLock::new();
    CELL.get_or_init(|| flat(include_str!("copy/feishu.json")))
}

/// DingTalk page phrases. Upstream `packages/connector/dingtalk/src/locales.ts`.
#[must_use]
pub fn dingtalk() -> &'static Phrases {
    static CELL: std::sync::OnceLock<Phrases> = std::sync::OnceLock::new();
    CELL.get_or_init(|| flat(include_str!("copy/dingtalk.json")))
}

/// WeCom page phrases. Upstream `packages/connector/wecom/src/locales.ts`.
#[must_use]
pub fn wecom() -> &'static Phrases {
    static CELL: std::sync::OnceLock<Phrases> = std::sync::OnceLock::new();
    CELL.get_or_init(|| flat(include_str!("copy/wecom.json")))
}

/// Tencent Meeting page phrases. Upstream `packages/connector/tencent-meeting/src/locales.ts`.
#[must_use]
pub fn tencent_meeting() -> &'static Phrases {
    static CELL: std::sync::OnceLock<Phrases> = std::sync::OnceLock::new();
    CELL.get_or_init(|| flat(include_str!("copy/tencent-meeting.json")))
}

/// Shared MCP account phrases. Upstream `packages/mcp/mcp-account/src/locales.ts`.
#[must_use]
pub fn mcp_shared() -> &'static Phrases {
    static CELL: std::sync::OnceLock<Phrases> = std::sync::OnceLock::new();
    CELL.get_or_init(|| flat(include_str!("copy/mcp-account.json")))
}

/// Linear account phrases. Upstream `packages/connector/linear/src/locales.ts`.
#[must_use]
pub fn linear() -> &'static McpPhrases {
    static CELL: std::sync::OnceLock<McpPhrases> = std::sync::OnceLock::new();
    CELL.get_or_init(|| nested(include_str!("copy/linear.json")))
}

/// Notion account phrases. Upstream `packages/connector/notion/src/locales.ts`.
#[must_use]
pub fn notion() -> &'static McpPhrases {
    static CELL: std::sync::OnceLock<McpPhrases> = std::sync::OnceLock::new();
    CELL.get_or_init(|| nested(include_str!("copy/notion.json")))
}

/// Tencent Docs account phrases. Upstream `packages/connector/tencent-docs/src/locales.ts`.
#[must_use]
pub fn tencent_docs() -> &'static McpPhrases {
    static CELL: std::sync::OnceLock<McpPhrases> = std::sync::OnceLock::new();
    CELL.get_or_init(|| nested(include_str!("copy/tencent-docs.json")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_phrases_ship_every_connector_language() {
        let title = feishu().text("section.title", &[]);
        let linear = linear().text(&["title"]);
        let shared = mcp_shared().text("action.retry", &[]);
        for lang in LANGUAGES {
            assert!(!title[lang].as_str().unwrap_or("").is_empty(), "{lang}");
            assert!(!linear[lang].as_str().unwrap_or("").is_empty(), "{lang}");
            assert!(!shared[lang].as_str().unwrap_or("").is_empty(), "{lang}");
        }
        assert!(
            feishu().text("detail.connectedAs", &[("name", "Ada")])["ja"]
                .as_str()
                .unwrap()
                .contains("Ada")
        );
    }
}
