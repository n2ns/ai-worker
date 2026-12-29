//! The result of a tool as a text for the model.

use nexus_core::{Image, Output};
use rmcp::model::{CallToolResult, ContentBlock, ResourceContents};
use std::sync::Arc;

/// So many characters of a result are enough for an answer that is spoken.
const LONGEST: usize = 12_000;
/// The model gets the guides of all servers at every step.
const GUIDE: usize = 6_000;

/// The kinds of pictures that the services take, and the most characters of one in Base64.
const PICTURES: [&str; 4] = ["image/png", "image/jpeg", "image/webp", "image/gif"];
const LARGEST: usize = 5 << 20;

pub fn of(result: &CallToolResult) -> Output {
    let parts: Vec<String> = result.content.iter().map(part).collect();
    let mut text = parts.join("\n");
    if text.trim().is_empty() {
        text = match &result.structured_content {
            Some(value) => value.to_string(),
            None => "（没有返回内容）".into(),
        };
    }
    let images = result.content.iter().filter_map(picture);
    Output {
        text: cut(&text),
        images: images.map(Arc::new).collect(),
    }
}

fn picture(content: &ContentBlock) -> Option<Image> {
    let ContentBlock::Image(image) = content else {
        return None;
    };
    let fits = PICTURES.contains(&&*image.mime_type) && image.data.len() <= LARGEST;
    fits.then(|| Image {
        mime: image.mime_type.to_string(),
        data: image.data.to_string(),
    })
}

fn part(content: &ContentBlock) -> String {
    match content {
        ContentBlock::Text(text) => text.text.clone(),
        ContentBlock::Image(image) if picture(content).is_some() => {
            format!("（一张图片，{}）", image.mime_type)
        }
        ContentBlock::Image(image) => {
            format!(
                "（一张图片，{}，格式不行或者太大，看不到内容）",
                image.mime_type
            )
        }
        ContentBlock::Audio(audio) => format!("（一段声音，{}，听不到内容）", audio.mime_type),
        ContentBlock::Resource(file) => match &file.resource {
            ResourceContents::TextResourceContents { uri, text, .. } => format!("{uri}\n{text}"),
            ResourceContents::BlobResourceContents { uri, .. } => {
                format!("（一个文件，看不到内容：{uri}）")
            }
            _ => "（看不到的内容）".into(),
        },
        ContentBlock::ResourceLink(link) => format!("{}：{}", link.name, link.uri),
        _ => "（看不到的内容）".into(),
    }
}

/// The begin of a text that is too long, with a note about the rest.
pub fn cut(text: &str) -> String {
    cut_to(text, LONGEST)
}

fn cut_to(text: &str, longest: usize) -> String {
    let Some((end, _)) = text.char_indices().nth(longest) else {
        return text.into();
    };
    let count = text.chars().count();
    format!(
        "{}\n（太长了，一共 {count} 个字，这里只有前 {longest} 个字）",
        &text[..end]
    )
}

/// What a server says about the use of its tools, whose names begin like the one here.
pub fn guide(server: &str, text: &str) -> String {
    format!("服务“{server}”：\n{}", cut_to(text.trim(), GUIDE))
}

#[test]
fn everything_becomes_text_and_nothing_is_too_long() {
    let result = |json| serde_json::from_value::<CallToolResult>(json).unwrap();
    let mixed = serde_json::json!({"content": [
        {"type": "text", "text": "晴"},
        {"type": "image", "data": "AAAA", "mimeType": "image/png"},
        {"type": "resource", "resource": {"uri": "file:///a", "text": "content"}},
        {"type": "resource_link", "uri": "file:///b", "name": "b"},
    ]});
    let expected = "晴\n（一张图片，image/png）\nfile:///a\ncontent\nb：file:///b";
    let mixed = of(&result(mixed));
    assert_eq!(mixed.text, expected);
    assert_eq!(mixed.images[0].data, "AAAA");
    let structured = serde_json::json!({"content": [], "structuredContent": {"a": 1}});
    assert_eq!(of(&result(structured)).text, r#"{"a":1}"#);
    assert_eq!(
        of(&result(serde_json::json!({"content": []}))).text,
        "（没有返回内容）"
    );

    let long = cut(&"字".repeat(LONGEST + 1));
    assert!(long.ends_with("（太长了，一共 12001 个字，这里只有前 12000 个字）"));
    assert_eq!(cut(&"字".repeat(LONGEST)).chars().count(), LONGEST);
}
