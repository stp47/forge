use crate::engine::llm::{Message, Origin, Role};

const RESTARTED: &str = "error: the turn was interrupted and this tool's result is unknown; \
     check the current state before retrying";

pub(crate) fn validate(messages: &[Message]) -> Result<(), String> {
    let mut i = 0;
    while i < messages.len() {
        let msg = &messages[i];
        if msg.role == Role::System || (msg.origin == Origin::Digest && i != 0) {
            return Err(format!("invalid context header at index {i}"));
        }
        if msg.role == Role::Tool || msg.tool_call_id.is_some() {
            return Err(format!("orphan tool result at context index {i}"));
        }
        if msg.role != Role::User && (msg.origin != Origin::Conversation || !msg.images.is_empty())
        {
            return Err(format!("invalid message provenance at context index {i}"));
        }
        if msg.origin == Origin::Images
            && (i == 0 || messages[i - 1].role != Role::Tool || msg.images.is_empty())
        {
            return Err(format!("incomplete image group at context index {i}"));
        }
        if !msg.tool_calls.is_empty() && (i == 0 || msg.role != Role::Assistant) {
            return Err(format!("invalid tool request at context index {i}"));
        }
        let request = i;
        i += 1;
        let mut ids = std::collections::HashSet::new();
        for call in &msg.tool_calls {
            if call.id.trim().is_empty()
                || call.name.trim().is_empty()
                || (msg.tool_calls.len() > 1 && !ids.insert(&call.id))
            {
                return Err(format!("invalid tool identity at context index {request}"));
            }
            if !messages.get(i).is_some_and(|result| {
                result.role == Role::Tool
                    && result.tool_calls.is_empty()
                    && result.origin == Origin::Conversation
                    && result.images.is_empty()
                    && result.tool_call_id.as_deref() == Some(call.id.as_str())
            }) {
                return Err(format!(
                    "missing or out-of-order tool result at context index {i}"
                ));
            }
            i += 1;
        }
    }
    Ok(())
}

pub(crate) fn image_message(count: usize) -> Message {
    Message::user(if count == 1 {
        "the requested image is attached below"
    } else {
        "the requested images are attached below"
    })
    .marked(Origin::Images)
}

pub(crate) fn synthetic(id: &str) -> Message {
    Message {
        role: Role::Tool,
        content: Some(RESTARTED.to_owned()),
        tool_calls: Vec::new(),
        tool_call_id: Some(id.to_owned()),
        origin: Default::default(),
        images: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::llm::{ImagePart, ToolCall};

    fn call(id: &str) -> ToolCall {
        ToolCall {
            id: id.to_owned(),
            name: "read".to_owned(),
            arguments: "{}".to_owned(),
        }
    }

    #[test]
    fn incomplete_history_requires_durable_repair() {
        let mut request = Message::assistant("inspect");
        request.tool_calls = vec![call("a"), call("b")];
        let mut h = vec![Message::user("q"), request];
        assert!(validate(&h).is_err());
        h.push(Message::tool_result("a", "first done"));
        assert!(validate(&h).is_err());
        h.push(synthetic("b"));
        assert!(validate(&h).is_ok());
        h.swap(2, 3);
        assert!(validate(&h).is_err());
        assert!(validate(&h[2..]).is_err());
    }

    #[test]
    fn restored_calls_must_be_unambiguous_within_each_batch() {
        let mut request = Message::assistant("inspect");
        request.tool_calls = vec![call("a"), call("a")];
        let mut h = vec![Message::user("q"), request, synthetic("a"), synthetic("a")];
        assert!(validate(&h).is_err());
        h[1].tool_calls.pop();
        h.insert(3, h[1].clone());
        assert!(validate(&h).is_ok());
        h[2].origin = Origin::Project;
        assert!(validate(&h).is_err());
        h[2].origin = Origin::Conversation;
        h[3].origin = Origin::Nudge;
        assert!(validate(&h).is_err());
    }

    #[test]
    fn attached_images_follow_a_complete_batch() {
        let mut request = Message::assistant("inspect");
        request.tool_calls.push(call("a"));
        let mut h = vec![
            Message::user("q"),
            request,
            Message::tool_result("a", "ok"),
            image_message(1),
        ];
        assert!(validate(&h).is_err());
        h[3].images.push(ImagePart {
            mime: "image/png".into(),
            base64: "AAAA".into(),
        });
        assert!(validate(&h).is_ok());
        assert!(validate(&h[1..]).is_err());
        assert!(validate(&h[3..]).is_err());
    }
}
