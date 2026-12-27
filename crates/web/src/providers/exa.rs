use super::http;
use crate::{api::FetchRequest, page::FETCH_TEXT_CHARS};
use serde_json::{Value, json};

pub(super) struct Exa {
    http: reqwest::Client,
    key: String,
}

impl Exa {
    pub fn new(http: reqwest::Client, key: String) -> Self {
        Self { http, key }
    }

    pub async fn contents(&self, req: &FetchRequest) -> Result<String, String> {
        let body = if req.options.highlights_for.is_some() {
            json!({"urls":[req.url],"highlights":{"query":req.options.highlights_for}})
        } else {
            json!({"urls":[req.url],"text":{"maxCharacters":FETCH_TEXT_CHARS+1}})
        };
        let request = self
            .http
            .post("https://api.exa.ai/contents")
            .header("x-api-key", &self.key);
        let (status, response) = http::post(request, &body).await?;
        if !(200..300).contains(&status) {
            return Err(format!("contents provider returned {status}"));
        }
        let value: Value =
            serde_json::from_slice(&response).map_err(|e| format!("invalid contents JSON: {e}"))?;
        extract(&value, req.options.highlights_for.is_some())
    }
}

fn extract(value: &Value, highlights_only: bool) -> Result<String, String> {
    let first = value
        .pointer("/results/0")
        .ok_or("no page returned by contents provider")?;
    if highlights_only {
        let text = first["highlights"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n");
        if text.is_empty() {
            return Err("No matching passages. Omit highlights_for to read the full page".into());
        }
        Ok(text)
    } else {
        first["text"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .map(str::to_owned)
            .ok_or_else(|| "no text returned by contents provider".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn highlights_and_full_documents_are_not_interchangeable() {
        let both = json!({"results":[{"text":"full","highlights":[" one ","","two"]}]});
        assert_eq!(extract(&both, false).unwrap(), "full");
        assert_eq!(extract(&both, true).unwrap(), "one\n\ntwo");
        assert!(extract(&json!({"results":[{"text":"full"}]}), true).is_err());
    }
}
