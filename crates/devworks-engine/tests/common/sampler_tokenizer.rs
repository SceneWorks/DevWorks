use serde_json::{Map, Value, json};
/// Deterministic offline ByteLevel BPE tokenizer JSON with all 256 byte tokens plus Qwen control
/// markers (`<|im_start|>`, `<|im_end|>`, `<think>`, `</think>`, `<tool_call>`, `</tool_call>`,
/// `<tool_response>`, `</tool_response>`). Zero network access, zero model weights, 100% lossless.
pub(super) fn deterministic_qwen_tokenizer_json() -> String {
    let mut byte_chars: Vec<(u8, char)> = Vec::with_capacity(256);
    let mut direct: Vec<u8> = Vec::new();
    for b in 33u8..=126 {
        direct.push(b);
    }
    for b in 161u8..=172 {
        direct.push(b);
    }
    for b in 174u8..=255 {
        direct.push(b);
    }
    let mut extra = 0u32;
    for b in 0u8..=255 {
        let ch = if direct.contains(&b) {
            char::from(b)
        } else {
            let mapped = char::from_u32(256 + extra).expect("valid unicode scalar");
            extra += 1;
            mapped
        };
        byte_chars.push((b, ch));
    }

    let mut vocab = Map::new();
    for (idx, (_, ch)) in byte_chars.into_iter().enumerate() {
        vocab.insert(ch.to_string(), json!(idx));
    }

    let specials = [
        (256u32, "<|im_start|>", true),
        (257u32, "<|im_end|>", true),
        (258u32, "<think>", false),
        (259u32, "</think>", false),
        (260u32, "<tool_call>", false),
        (261u32, "</tool_call>", false),
        (262u32, "<tool_response>", true),
        (263u32, "</tool_response>", true),
    ];
    let added_tokens: Vec<Value> = specials
        .iter()
        .map(|(id, content, special)| {
            json!({
                "id": id,
                "content": content,
                "single_word": false,
                "lstrip": false,
                "rstrip": false,
                "normalized": false,
                "special": special
            })
        })
        .collect();

    let doc = json!({
        "version": "1.0",
        "truncation": null,
        "padding": null,
        "added_tokens": added_tokens,
        "normalizer": null,
        "pre_tokenizer": {
            "type": "ByteLevel",
            "add_prefix_space": false,
            "trim_offsets": true,
            "use_regex": false
        },
        "post_processor": null,
        "decoder": {
            "type": "ByteLevel",
            "add_prefix_space": true,
            "trim_offsets": true,
            "use_regex": true
        },
        "model": {
            "type": "BPE",
            "dropout": null,
            "unk_token": null,
            "continuing_subword_prefix": null,
            "end_of_word_suffix": null,
            "fuse_unk": false,
            "byte_fallback": false,
            "vocab": vocab,
            "merges": []
        }
    });
    serde_json::to_string(&doc).expect("serialize tokenizer json")
}
