//! Error bodies: the one-line summary kept on a failed record, and LM Studio's context-overflow refusal
//! parsed into the prompt size and context length so the feed can show `rejected (ctx N)`. The message
//! patterns are LMS-Monitor's, which read them from the server log; here they arrive as a 4xx or 5xx body
//! or as an error frame inside an open 200 stream. LM Studio 0.4.25 sends the "tokens to keep" wording
//! with no numbers at all, so the pipeline takes the context length from the model list.

use serde_json::Value;

/// A server's error message is cut here before it is kept.
pub const ERROR_MESSAGE_MAX: usize = 256;

/// `text` on one line: every control character (a line break, a tab, an escape) and every run of white
/// space is one space. A server's message is kept on a record, shown in a table cell and written into a
/// log line; one that brought its own line breaks would write lines of its own into that log.
pub fn one_line(text: &str) -> String {
    text.split(|c: char| c.is_control() || c.is_whitespace())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// The message of an error body: `error.message` when that is a string, `error` itself when it is one,
/// a top-level `message`, the message of a `detail` (`detail_message`), otherwise the first line of the
/// text. On one line (`one_line`) and cut at `ERROR_MESSAGE_MAX` on a character boundary.
pub fn error_summary(body: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(body);
    let message = match serde_json::from_str::<Value>(text.trim()) {
        Ok(json) => in_stream_error(&json)
            .or_else(|| {
                json.get("message")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .or_else(|| detail_message(&json)),
        Err(_) => text
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .map(str::to_string),
    }?;
    let message = one_line(&message);
    (!message.is_empty()).then(|| truncate(&message, ERROR_MESSAGE_MAX).to_string())
}

/// The message of an error frame, or `None` for anything else. An OpenAI-compatible server can answer
/// inside an open 200 stream with one `{"error": {"message": "…"}}` frame and close; LM Studio does so for
/// a prompt over its context length. The message is `error.message` when that is a string, `error` itself
/// when it is one, otherwise the `error` value as JSON; a null `error` is no error.
pub fn in_stream_error(frame: &Value) -> Option<String> {
    let error = frame.as_object()?.get("error")?;
    let message = match error {
        Value::Null => return None,
        Value::String(s) => s.clone(),
        Value::Object(fields) => match fields.get("message") {
            Some(Value::String(s)) => s.clone(),
            _ => error.to_string(),
        },
        other => other.to_string(),
    };
    Some(truncate(&one_line(&message), 1024).to_string())
}

/// The message of a `{"detail": …}` error body, the shape Higgsfield answers with: the detail itself when
/// it is a string; for a list (a refused parameter) each item's field and `msg`; for an object its
/// `message`. Never the detail as a whole: a validation item also carries the value it refused, which is
/// part of the client's request, and this line is logged.
///
/// The field is named only when its name is a plain word (`field_name`). For a parameter the API does not
/// know, the item's `loc` ends in the name as the client wrote it, and that is the client's text too.
fn detail_message(body: &Value) -> Option<String> {
    match body.as_object()?.get("detail")? {
        Value::String(text) => Some(text.clone()),
        Value::Array(items) => {
            let parts: Vec<String> = items
                .iter()
                .filter_map(|item| {
                    let message = item.get("msg")?.as_str()?;
                    let field = item
                        .get("loc")
                        .and_then(Value::as_array)
                        .and_then(|loc| loc.last())
                        .and_then(field_name);
                    Some(match field {
                        Some(field) => format!("{field}: {message}"),
                        None => message.to_string(),
                    })
                })
                .collect();
            (!parts.is_empty()).then(|| parts.join("; "))
        }
        Value::Object(fields) => fields
            .get("message")
            .and_then(Value::as_str)
            .map(str::to_string),
        _ => None,
    }
}

/// The last step of a validation item's `loc`, as it is shown: an index, or a name that is a plain word
/// of at most 64 letters, digits, `_`, `-` and `.`. Anything else is left out, and the message stands
/// without its field.
fn field_name(last: &Value) -> Option<String> {
    match last {
        Value::Number(index) => Some(index.to_string()),
        Value::String(name) => {
            let plain = !name.is_empty()
                && name.len() <= 64
                && name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'));
            plain.then(|| name.clone())
        }
        _ => None,
    }
}

/// `(input_tokens, context_length)` when `message` is one of the engines' context-overflow errors.
pub fn parse_overflow(message: &str) -> Option<(Option<u64>, Option<u64>)> {
    // MLX engine: "Input does not fit in context length. The input has 359277 tokens, but the context
    // length only supports 262144 tokens."
    if message.contains("Input does not fit in context length") {
        return Some((
            number_before_tokens(message, "The input has "),
            number_before_tokens(message, "only supports "),
        ));
    }
    // llama.cpp engine (Linux llmster): "request (94920 tokens) exceeds the available context size
    // (8192 tokens), try increasing it", sometimes wrapped in an "Engine protocol predict request
    // returned 400: {json}" line.
    if message.contains("exceeds the available context size") {
        return Some((
            number_before_tokens(message, "request ("),
            number_before_tokens(message, "available context size ("),
        ));
    }
    // Any engine, when the overflow policy cannot keep the start of the prompt: "(n_keep: 13055 >=
    // n_ctx: 4096)"; n_keep is not the whole prompt, so only the context length is taken. LM Studio
    // 0.4.25 (MLX) sends this wording without the numbers (fixtures `*-context-overflow.*`).
    if message.contains("tokens to keep from the initial prompt is greater than the context length")
    {
        return Some((None, number_after(message, "n_ctx: ")));
    }
    None
}

/// The number right after `label`, provided ` tokens` follows it, so a message cut mid-number cannot yield
/// a smaller one.
fn number_before_tokens(message: &str, label: &str) -> Option<u64> {
    let (number, rest) = digits_after(message, label)?;
    rest.starts_with(" tokens").then(|| number.parse().ok())?
}

/// The number right after `label`, provided something other than a digit follows it.
fn number_after(message: &str, label: &str) -> Option<u64> {
    let (number, rest) = digits_after(message, label)?;
    (!rest.is_empty()).then(|| number.parse().ok())?
}

fn digits_after<'a>(message: &'a str, label: &str) -> Option<(&'a str, &'a str)> {
    let (_, after) = message.split_once(label)?;
    let digits = after.len() - after.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    (digits > 0).then(|| after.split_at(digits))
}

/// At most `max` bytes, cut on a character boundary.
pub fn truncate(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixture_ollama_error_bodies_summarise_to_their_message() {
        let native = include_bytes!("../../../fixtures/ollama/api-embed-400-unsupported.json");
        assert_eq!(
            error_summary(native).as_deref(),
            Some("input after truncation exceeds maximum context length")
        );
        let legacy = include_bytes!("../../../fixtures/ollama/api-embeddings-500-unsupported.json");
        assert_eq!(
            error_summary(legacy).as_deref(),
            Some("this model does not support embeddings")
        );
        let openai = include_bytes!("../../../fixtures/ollama/v1-embeddings-400-unsupported.json");
        assert_eq!(
            error_summary(openai).as_deref(),
            Some("input after truncation exceeds maximum context length")
        );
    }

    /// The cloud providers refuse an unknown model with a 404 in their ordinary error shapes.
    #[test]
    fn fixture_cloud_error_bodies_summarise_to_their_message() {
        let anthropic = include_bytes!("../../../fixtures/anthropic/v1-models-404.json");
        assert_eq!(
            error_summary(anthropic).as_deref(),
            Some("model: claude-no-such-model")
        );
        let google = include_bytes!("../../../fixtures/gemini/404-bad-model.json");
        let message = error_summary(google).unwrap();
        assert!(
            message.starts_with("models/gemini-no-such-model is not found for API version v1beta"),
            "{message}"
        );
    }

    #[test]
    fn fixture_lmstudio_overflow_bodies_are_rejections_without_numbers() {
        // LM Studio 0.4.25 (MLX), a 6000-token prompt into a 2048-token context: 400 on the OpenAI and
        // native chat and completion routes, 500 on /v1/messages and /v1/responses, one wording for all.
        let bodies: [&[u8]; 5] = [
            include_bytes!("../../../fixtures/lmstudio/v1-chat-400-context-overflow.json"),
            include_bytes!("../../../fixtures/lmstudio/api-v0-chat-400-context-overflow.json"),
            include_bytes!("../../../fixtures/lmstudio/v1-completions-400-context-overflow.json"),
            include_bytes!("../../../fixtures/lmstudio/v1-messages-500-context-overflow.json"),
            include_bytes!("../../../fixtures/lmstudio/v1-responses-500-context-overflow.json"),
        ];
        for body in bodies {
            let summary = error_summary(body).unwrap();
            assert!(
                summary.starts_with(
                    "The number of tokens to keep from the initial prompt is greater than the context length"
                ),
                "{summary}"
            );
            assert_eq!(parse_overflow(&summary), Some((None, None)));
        }
    }

    const MLX: &str = "Input does not fit in context length. The input has 359277 tokens, but the context length only supports 262144 tokens.";
    const LLAMA: &str = "request (94920 tokens) exceeds the available context size (8192 tokens), try increasing it";

    #[test]
    fn overflow_messages_yield_their_numbers() {
        assert_eq!(parse_overflow(MLX), Some((Some(359_277), Some(262_144))));
        assert_eq!(parse_overflow(LLAMA), Some((Some(94_920), Some(8192))));
        assert_eq!(
            parse_overflow(
                "Engine protocol predict request returned 400: {\"error\":{\"message\":\"request (94920 tokens) exceeds the available context size (8192 tokens), try increasing it\"}}"
            ),
            Some((Some(94_920), Some(8192)))
        );
        assert_eq!(
            parse_overflow(
                "the number of tokens to keep from the initial prompt is greater than the context length (n_keep: 13055 >= n_ctx: 4096)"
            ),
            Some((None, Some(4096)))
        );
        assert_eq!(
            parse_overflow("Input does not fit in context length. The input has 3592"),
            Some((None, None)),
            "a cut-off number is not a number"
        );
        assert_eq!(parse_overflow("model 'qwen9' not found"), None);
    }

    #[test]
    fn error_summaries_come_from_json_or_the_first_text_line() {
        assert_eq!(
            error_summary(br#"{"error":{"message":"too many requests","type":"api_error"}}"#)
                .as_deref(),
            Some("too many requests")
        );
        assert_eq!(
            error_summary(br#"{"error":"model 'qwen9' not found"}"#).as_deref(),
            Some("model 'qwen9' not found")
        );
        assert_eq!(
            error_summary(br#"{"message":"bad things"}"#).as_deref(),
            Some("bad things")
        );
        assert_eq!(
            error_summary(b"\n  upstream unreachable\nmore").as_deref(),
            Some("upstream unreachable")
        );
        assert_eq!(error_summary(b""), None);
        assert_eq!(error_summary(br#"{"error": null}"#), None);
        let long = format!(
            "{{\"error\":\"{}\u{e9}\"}}",
            "x".repeat(ERROR_MESSAGE_MAX - 1)
        );
        assert_eq!(
            error_summary(long.as_bytes()).unwrap().len(),
            ERROR_MESSAGE_MAX - 1,
            "cut on a character boundary"
        );
    }

    /// Higgsfield's three error shapes, as its reference gives them. The validation item's `input` is the
    /// client's own value and stays out of the summary.
    #[test]
    fn a_detail_summarises_to_its_message_and_never_to_the_refused_input() {
        assert_eq!(
            error_summary(br#"{"detail":"Invalid credentials"}"#).as_deref(),
            Some("Invalid credentials")
        );
        assert_eq!(
            error_summary(
                br#"{"detail":{"code":"account_queue_full","message":"Too many queued generations for this account","retryable":true,"limit":40,"retry_after_seconds":30}}"#
            )
            .as_deref(),
            Some("Too many queued generations for this account")
        );
        let validation = br#"{"detail":[{"type":"literal_error","loc":["body","resolution"],"msg":"Input should be '1k' or '2k'","input":"a secret the client sent"},{"type":"missing","loc":["body","prompt"],"msg":"Field required","input":{"resolution":"8k"}}]}"#;
        assert_eq!(
            error_summary(validation).as_deref(),
            Some("resolution: Input should be '1k' or '2k'; prompt: Field required")
        );
        assert_eq!(
            error_summary(br#"{"detail":[{"loc":["body",0],"msg":"too long"},{"msg":"bad"}]}"#)
                .as_deref(),
            Some("0: too long; bad")
        );
        for unreadable in [
            r#"{"detail":{"code":"x","input":"a secret the client sent"}}"#,
            r#"{"detail":[{"input":"a secret the client sent"}]}"#,
            r#"{"detail":7}"#,
            r#"{"detail":null}"#,
            r#"{"detail":""}"#,
        ] {
            assert_eq!(error_summary(unreadable.as_bytes()), None, "{unreadable}");
        }
    }

    /// A summary is one line, whoever wrote the text. A validation error for a parameter the API does not
    /// know names it as the client spelled it, and a client can spell a line break: the name is shown
    /// only when it is a plain word, and no message brings a line of its own into the log.
    #[test]
    fn a_summary_is_one_line_and_names_a_field_only_by_a_plain_word() {
        let invented = serde_json::json!({"detail": [{
            "type": "extra_forbidden",
            "loc": ["body", "k\nFAKE 12:00:00 anthropic claude | prompt=1 gen=1"],
            "msg": "Extra inputs are not permitted",
            "input": 1,
        }]});
        assert_eq!(
            error_summary(invented.to_string().as_bytes()).as_deref(),
            Some("Extra inputs are not permitted"),
            "the client's spelling of the field is left out"
        );
        for (name, shown) in [
            ("my_param", Some("my_param")),
            ("image.url", Some("image.url")),
            ("x-1", Some("x-1")),
            ("with space", None),
            ("semi;colon", None),
            ("\u{1b}[31mred", None),
            ("", None),
        ] {
            let item = serde_json::json!({"detail": [{"loc": ["body", name], "msg": "refused"}]});
            let expected = match shown {
                Some(name) => format!("{name}: refused"),
                None => "refused".to_string(),
            };
            assert_eq!(
                error_summary(item.to_string().as_bytes()).as_deref(),
                Some(expected.as_str()),
                "{name:?}"
            );
        }
        let long =
            serde_json::json!({"detail": [{"loc": ["body", "a".repeat(65)], "msg": "refused"}]});
        assert_eq!(
            error_summary(long.to_string().as_bytes()).as_deref(),
            Some("refused")
        );
        // A message with line breaks, a tab and an escape of its own, in each place a message is read.
        let broken = "first line\r\nsecond\tline\n\n\u{1b}[2Jthird";
        let one = "first line second line [2Jthird";
        for body in [
            serde_json::json!({"error": {"message": broken}}),
            serde_json::json!({"error": broken}),
            serde_json::json!({"message": broken}),
            serde_json::json!({"detail": broken}),
            serde_json::json!({"detail": {"message": broken}}),
            serde_json::json!({"detail": [{"msg": broken}]}),
        ] {
            assert_eq!(
                error_summary(body.to_string().as_bytes()).as_deref(),
                Some(one),
                "{body}"
            );
        }
        assert_eq!(
            in_stream_error(&serde_json::json!({"error": {"message": broken}})).as_deref(),
            Some(one)
        );
        assert_eq!(one_line("  a \u{2028} b\u{0}c  "), "a b c");
        assert_eq!(one_line(" \n\t "), "");
        // The overflow wording is still read out of a message that came on several lines.
        let wrapped = "Input does not fit in context length.\nThe input has 359277 tokens,\nbut the context length only supports 262144 tokens.";
        let summary = error_summary(
            serde_json::json!({"error": {"message": wrapped}})
                .to_string()
                .as_bytes(),
        )
        .unwrap();
        assert_eq!(
            parse_overflow(&summary),
            Some((Some(359_277), Some(262_144)))
        );
    }

    #[test]
    fn in_stream_errors_follow_the_shapes_servers_use() {
        use serde_json::json;
        assert_eq!(
            in_stream_error(&json!({"error": {"message": MLX}})).as_deref(),
            Some(MLX)
        );
        assert_eq!(
            in_stream_error(&json!({"error": "slot busy"})).as_deref(),
            Some("slot busy")
        );
        assert_eq!(
            in_stream_error(&json!({"error": {"code": 503, "type": "server_error"}})).as_deref(),
            Some(r#"{"code":503,"type":"server_error"}"#)
        );
        assert_eq!(in_stream_error(&json!({"error": null})), None);
        assert_eq!(
            in_stream_error(&json!({"choices": [], "usage": {"total_tokens": 9}})),
            None
        );
        assert_eq!(in_stream_error(&json!("error")), None);
    }
}
