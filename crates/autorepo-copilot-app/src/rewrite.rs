use std::collections::HashMap;

use serde_json::{Map, Value};

/// True when `bytes` is exactly a hyphenated UUID (any case).
pub fn is_uuid_bytes(bytes: &[u8]) -> bool {
    bytes.len() == 36
        && bytes.iter().enumerate().all(|(index, byte)| match index {
            8 | 13 | 18 | 23 => *byte == b'-',
            _ => byte.is_ascii_hexdigit(),
        })
}

pub fn is_uuid(text: &str) -> bool {
    is_uuid_bytes(text.as_bytes())
}

/// Every UUID-shaped substring of `text`.
pub fn find_uuids(text: &str) -> Vec<&str> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut index = 0;
    while index + 36 <= bytes.len() {
        if is_uuid_bytes(&bytes[index..index + 36]) {
            out.push(&text[index..index + 36]);
            index += 36;
        } else {
            index += 1;
        }
    }
    out
}

/// Rewrites ids and home paths in text and JSON values, in the same order as the prototype:
/// mapped ids, then the source home, then extra (already target-form) worktree paths.
#[derive(Debug, Clone, Default)]
pub struct Rewriter {
    ids: HashMap<String, String>,
    paths: Vec<(String, String)>,
    extra_paths: Vec<(String, String)>,
}

impl Rewriter {
    pub fn new(ids: HashMap<String, String>, old_home: &str, new_home: &str) -> Self {
        let mut rewriter = Self {
            ids: ids.into_iter().filter(|(old, new)| old != new).collect(),
            paths: Vec::new(),
            extra_paths: Vec::new(),
        };
        rewriter.paths = path_variants(old_home, new_home);
        rewriter
    }

    pub fn id(&self, old: &str) -> String {
        self.ids.get(old).cloned().unwrap_or_else(|| old.to_owned())
    }

    pub fn set_id(&mut self, old: &str, new: &str) {
        if old != new {
            self.ids.insert(old.to_owned(), new.to_owned());
        }
    }

    /// Rewrite `old` (already in target-home form) to `new` wherever it is a whole path.
    pub fn add_path(&mut self, old: &str, new: &str) {
        self.extra_paths.extend(path_variants(old, new));
        self.extra_paths
            .sort_by_key(|pair| std::cmp::Reverse(pair.0.len()));
    }

    pub fn text(&self, text: &str) -> String {
        let text = self.replace_ids(text);
        let text = replace_paths(&text, &self.paths);
        replace_paths(&text, &self.extra_paths)
    }

    pub fn value(&self, value: &Value) -> Value {
        match value {
            Value::String(text) => Value::String(self.text(text)),
            Value::Array(items) => {
                Value::Array(items.iter().map(|item| self.value(item)).collect())
            }
            Value::Object(map) => Value::Object(
                map.iter()
                    .map(|(key, item)| (self.text(key), self.value(item)))
                    .collect::<Map<_, _>>(),
            ),
            other => other.clone(),
        }
    }

    fn replace_ids(&self, text: &str) -> String {
        if self.ids.is_empty() || text.len() < 36 {
            return text.to_owned();
        }
        let bytes = text.as_bytes();
        let mut out = String::with_capacity(text.len());
        let mut copied = 0;
        let mut index = 0;
        while index + 36 <= bytes.len() {
            if is_uuid_bytes(&bytes[index..index + 36])
                && let Some(new) = self.ids.get(&text[index..index + 36])
            {
                out.push_str(&text[copied..index]);
                out.push_str(new);
                index += 36;
                copied = index;
            } else {
                index += 1;
            }
        }
        out.push_str(&text[copied..]);
        out
    }
}

/// Backslash, forward-slash and JSON-escaped forms of a path pair, longest first.
fn path_variants(old: &str, new: &str) -> Vec<(String, String)> {
    let old = old.trim_end_matches(['\\', '/']);
    let new = new.trim_end_matches(['\\', '/']);
    if old.is_empty() || old == new {
        return Vec::new();
    }
    let mut pairs = vec![
        (old.to_owned(), new.to_owned()),
        (old.replace('\\', "/"), new.replace('\\', "/")),
        (json_escape(old), json_escape(new)),
    ];
    pairs.sort_by_key(|pair| std::cmp::Reverse(pair.0.len()));
    pairs.dedup();
    pairs
}

fn json_escape(text: &str) -> String {
    let quoted = Value::String(text.to_owned()).to_string();
    quoted[1..quoted.len() - 1].to_owned()
}

/// Case-insensitive replace of each `old` that is not followed by a name character, in one
/// left-to-right pass so replacements are never rewritten again.
fn replace_paths(text: &str, pairs: &[(String, String)]) -> String {
    if pairs.is_empty() {
        return text.to_owned();
    }
    let lower = text.to_ascii_lowercase();
    let lowered = pairs
        .iter()
        .map(|(old, new)| (old.to_ascii_lowercase(), new.as_str()))
        .collect::<Vec<_>>();
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    let mut index = 0;
    while index < bytes.len() {
        let hit = lowered.iter().find(|(old, _)| {
            lower.as_bytes()[index..].starts_with(old.as_bytes())
                && !bytes.get(index + old.len()).is_some_and(|next| {
                    next.is_ascii_alphanumeric() || matches!(next, b'_' | b'.' | b'-')
                })
        });
        if let Some((old, new)) = hit {
            out.push_str(&text[copied..index]);
            out.push_str(new);
            index += old.len();
            copied = index;
        } else {
            index += 1;
        }
    }
    out.push_str(&text[copied..]);
    out
}

/// Case-sensitive literal replacement that reports whether anything changed.
pub fn replace_literal(text: &str, find: &str, replace: &str) -> Option<String> {
    (!find.is_empty() && text.contains(find)).then(|| text.replace(find, replace))
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "11111111-1111-4111-8111-111111111111";
    const B: &str = "22222222-2222-4222-8222-222222222222";

    #[test]
    fn rewrites_ids_then_home_paths_in_every_form() {
        let rewriter = Rewriter::new(
            HashMap::from([(A.to_owned(), B.to_owned())]),
            r"C:\Users\Old\.copilot",
            r"D:\Demo\home",
        );
        let text = format!(
            r#"{A} c:\users\old\.copilot\session-state\{A} C:/Users/Old/.copilot/x "C:\\Users\\Old\\.copilot\\y" C:\Users\Old\.copilot-other"#
        );
        assert_eq!(
            rewriter.text(&text),
            format!(
                r#"{B} D:\Demo\home\session-state\{B} D:/Demo/home/x "D:\\Demo\\home\\y" C:\Users\Old\.copilot-other"#
            )
        );
    }

    #[test]
    fn extra_paths_match_whole_names_only() {
        let mut rewriter = Rewriter::new(HashMap::new(), "", "");
        rewriter.add_path(r"D:\w\repo", r"D:\w\repo-restored-abc123");
        assert_eq!(
            rewriter.text(r"D:\w\repo\src D:\w\repo2 D:\w\repo"),
            r"D:\w\repo-restored-abc123\src D:\w\repo2 D:\w\repo-restored-abc123"
        );
    }

    #[test]
    fn finds_uuids_and_keeps_multibyte_text() {
        assert_eq!(find_uuids(&format!("é{A}é")), vec![A]);
        let rewriter = Rewriter::new(HashMap::from([(A.to_owned(), B.to_owned())]), "", "");
        assert_eq!(rewriter.text(&format!("é{A}é")), format!("é{B}é"));
    }
}
