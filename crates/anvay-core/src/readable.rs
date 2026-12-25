use serde_json::Value;

use crate::Content;

impl Content {
    /// The content as text for people, prompts and search. JSON becomes its
    /// fields in alphabetical order, so equal payloads read the same:
    /// `company: Atlas; tags: (a, b)`.
    #[must_use]
    pub fn readable(&self) -> String {
        match self {
            Self::Text { text } => text.clone(),
            Self::Json { data } => {
                let mut text = String::new();
                write(&mut text, data, false);
                text
            }
        }
    }
}

/// Validation limits how deep a value can nest.
fn write(text: &mut String, value: &Value, nested: bool) {
    match value {
        Value::Null => text.push_str("none"),
        Value::Bool(value) => text.push_str(if *value { "yes" } else { "no" }),
        Value::Number(number) => text.push_str(&number.to_string()),
        Value::String(value) => text.push_str(value),
        Value::Array(items) => group(text, nested, items, ", ", |text, item| {
            write(text, item, true);
        }),
        Value::Object(fields) => group(text, nested, fields, "; ", |text, (name, value)| {
            text.push_str(name);
            text.push_str(": ");
            write(text, value, true);
        }),
    }
}

fn group<T>(
    text: &mut String, nested: bool, items: impl IntoIterator<Item = T>, separator: &str,
    mut each: impl FnMut(&mut String, T),
) {
    if nested {
        text.push('(');
    }
    for (index, item) in items.into_iter().enumerate() {
        if index > 0 {
            text.push_str(separator);
        }
        each(text, item);
    }
    if nested {
        text.push(')');
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use crate::Content;

    #[test]
    fn json_reads_as_its_fields() {
        let data = json!({
            "company": "Atlas", "score": 1.5, "ok": false, "owner": null,
            "tags": ["a", "b"], "contact": { "city": "Pune", "ids": [] },
        });
        assert_eq!(
            Content::Json { data }.readable(),
            "company: Atlas; contact: (city: Pune; ids: ()); ok: no; owner: none; \
             score: 1.5; tags: (a, b)"
        );
        assert_eq!(Content::Json { data: json!("plain") }.readable(), "plain");
        assert_eq!(Content::Text { text: "as is".into() }.readable(), "as is");
    }
}
